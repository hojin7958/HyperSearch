#![cfg(windows)]
#![allow(unsafe_op_in_unsafe_fn)]
use quickfind::{cache, indexer, native_app, settings::Settings};
use std::{
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    UI::{Controls::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn find_own_window(class: &str) -> HWND {
    let class = wide(class);
    let mut previous = std::ptr::null_mut();
    loop {
        let hwnd = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                previous,
                class.as_ptr(),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return hwnd;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == std::process::id() {
            return hwnd;
        }
        previous = hwnd;
    }
}

#[track_caller]
fn until(mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "UI condition timed out"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn text(hwnd: HWND) -> String {
    let mut value = vec![0u16; 1024];
    let count = unsafe { GetWindowTextW(hwnd, value.as_mut_ptr(), value.len() as i32) };
    String::from_utf16_lossy(&value[..count.max(0) as usize])
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let main = find_own_window("QuickFind.MainWindow");
        if !main.is_null() {
            unsafe {
                PostMessageW(main, WM_APP + 4, 0, 0);
            }
        }
        if let Ok(path) = self.0.canonicalize() {
            assert!(path.starts_with(std::env::temp_dir().canonicalize().unwrap()));
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

// Post keystrokes only to this test's Win32 thread. The thread-local hook
// supplies modifiers without ever sending system-wide input to other apps.
const FIXTURE_KEY: u32 = WM_APP + 801;
const FIXTURE_RESET: u32 = WM_APP + 802;
thread_local! {static ORIGINAL: std::cell::RefCell<[u8;256]>=const{std::cell::RefCell::new([0;256])};}
unsafe extern "system" fn keys(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 && w == PM_REMOVE as usize && l != 0 {
        let m = &mut *(l as *mut MSG);
        if m.message == FIXTURE_KEY {
            ORIGINAL.with_borrow_mut(|old| {
                GetKeyboardState(old.as_mut_ptr());
                let mut state = *old;
                state[VK_CONTROL as usize] = if m.lParam != 0 { 128 } else { 0 };
                state[VK_MENU as usize] = 0;
                state[VK_SHIFT as usize] = 0;
                SetKeyboardState(state.as_ptr());
            });
            SetFocus(m.hwnd);
            m.message = WM_KEYDOWN;
            m.lParam = 1;
        } else if m.message == FIXTURE_RESET {
            ORIGINAL.with_borrow(|old| {
                SetKeyboardState(old.as_ptr());
            });
            m.message = WM_NULL;
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, w, l)
}
fn press(hwnd: HWND, vk: u16, control: bool) {
    unsafe {
        assert!(!hwnd.is_null());
        assert_ne!(
            PostMessageW(hwnd, FIXTURE_KEY, vk as usize, control as isize),
            0
        );
        assert_ne!(
            PostMessageW(find_own_window("QuickFind.MainWindow"), FIXTURE_RESET, 0, 0),
            0
        );
    }
}
// Exercise per-monitor transitions without changing the workstation display.
fn check_dpi(window: HWND, controls: &[i32]) {
    use windows_sys::Win32::{
        Graphics::Gdi::{GetObjectW, LOGFONTW},
        UI::HiDpi::GetDpiForWindow,
    };
    unsafe {
        let bounds = |window: HWND| {
            let mut rect = RECT::default();
            assert_ne!(GetWindowRect(window, &mut rect), 0);
            rect
        };
        let original = bounds(window);
        let dpi = GetDpiForWindow(window);
        let send = |scale: u32, rect: &RECT| {
            SendMessageW(
                window,
                WM_DPICHANGED,
                ((scale << 16) | scale) as usize,
                rect as *const _ as isize,
            );
        };
        send(
            192,
            &RECT {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1440,
            },
        );
        let outer = bounds(window);
        for &id in controls {
            let child = get(window, id);
            let r = bounds(child);
            assert!(
                r.left >= outer.left
                    && r.top >= outer.top
                    && r.right <= outer.right
                    && r.bottom <= outer.bottom
            );
            assert!(r.right > r.left && r.bottom > r.top);
            let h = SendMessageW(child, WM_GETFONT, 0, 0);
            let mut font: LOGFONTW = std::mem::zeroed();
            assert_ne!(
                GetObjectW(
                    h as _,
                    size_of::<LOGFONTW>() as i32,
                    (&mut font as *mut LOGFONTW).cast()
                ),
                0
            );
            assert_eq!(font.lfHeight, -48, "18 pt at 192 dpi (control {id})");
        }
        send(dpi, &original);
    }
}
fn check_explorer(list: HWND, expected: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    // This optional test is the only one that opens an Explorer window.
    // Never close a pre-existing Explorer window or an unrelated folder.
    let mut existing = Vec::new();
    unsafe {
        let mut window = std::ptr::null_mut();
        loop {
            window = FindWindowExW(
                std::ptr::null_mut(),
                window,
                wide("CabinetWClass").as_ptr(),
                std::ptr::null(),
            );
            if window.is_null() {
                break;
            }
            existing.push((window as usize).to_string());
        }
    }
    press(list, VK_RETURN, true);
    let output=std::process::Command::new("powershell.exe")
        .creation_flags(0x08000000)
        .env("HF_EXPECTED_ITEM",expected).env("HF_EXISTING_WINDOWS",existing.join(","))
        .args(["-NoProfile","-NonInteractive","-Command",r#"
$root = [IO.Path]::GetDirectoryName($env:HF_EXPECTED_ITEM)
$shell = New-Object -ComObject Shell.Application
$until = (Get-Date).AddSeconds(12)
do {
    foreach ($window in $shell.Windows()) {
        if ($window.Document.Folder.Self.Path -ne $root) { continue }
        $selected = @($window.Document.SelectedItems() | ForEach-Object { $_.Path })
        if ($selected.Count -eq 1 -and $selected[0] -eq $env:HF_EXPECTED_ITEM) {
            if (($env:HF_EXISTING_WINDOWS -split ',') -notcontains ([string]$window.HWND) -and $window.Document.Folder.Self.Path -eq $root) {
                $window.Quit()
            }
            exit 0
        }
    }
    Start-Sleep -Milliseconds 120
} while ((Get-Date) -lt $until)
exit 2
"#]).output().unwrap();
    assert!(
        output.status.success(),
        "Explorer selection did not match the Korean fixture"
    );
    println!("Ctrl+Enter selected the expected Korean path in Explorer");
}
fn panel() -> HWND {
    find_own_window("Hyperfinder.Tools")
}
fn get(window: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(window, id) }
}
fn set(window: HWND, s: &str) {
    unsafe {
        assert_ne!(SetWindowTextW(window, wide(s).as_ptr()), 0);
    }
}
fn close_panel() {
    press(get(panel(), 307), VK_ESCAPE, false);
    until(|| panel().is_null());
}
fn bmp(w: u32, h: u32) -> Vec<u8> {
    let len = 54 + w * h * 4;
    let mut bytes = vec![0; len as usize];
    bytes[..2].copy_from_slice(b"BM");
    for (at, value) in [
        (2, len),
        (10, 54),
        (14, 40),
        (18, w),
        (22, h),
        (26, 0x00200001),
        (34, w * h * 4),
    ] {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    for c in bytes[54..].as_chunks_mut::<4>().0 {
        c.copy_from_slice(&[60, 155, 214, 255]);
    }
    bytes
}
#[test]
fn search_help_favourites_preview_and_escape_are_isolated() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let f = Fixture(std::env::temp_dir().join(format!(
        "hyperfinder-ui-tools-{}-{unique}",
        std::process::id()
    )));
    let root = f.0.join("파일");
    let data = f.0.join("data");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(
        root.join("2026 월간 보고서.txt"),
        "한글 미리보기\n두 번째 줄",
    )
    .unwrap();
    std::fs::write(root.join("보고서 2026 임시.md"), "임시").unwrap();
    std::fs::write(root.join("안내.pdf"), "metadata only").unwrap();
    std::fs::write(root.join("샘플 사진.bmp"), bmp(2400, 120)).unwrap();
    let settings = Settings {
        roots: vec![root],
        fast_index: false,
        check_updates_on_startup: false,
        hotkey: "Ctrl+Alt+Shift+F21".into(),
        font_size: 18.,
        window_size: [740., 510.],
        ..Settings::default()
    };
    let index = indexer::scan(&settings.roots, &AtomicBool::new(false), |_| {}).unwrap();
    cache::save(&data.join("index.bin"), &index).unwrap();
    unsafe { std::env::set_var("QUICKFIND_DATA_DIR", &data) };
    let ui = std::thread::spawn(move || native_app::run(settings));
    let main = || find_own_window("QuickFind.MainWindow");
    until(|| {
        !main().is_null() && !get(main(), 108).is_null() && unsafe { IsWindowVisible(main()) } != 0
    });
    let main = main();
    let list = get(main, 108);
    let edit = get(main, 100);
    let status = get(main, 110);
    let has_rows = |n| unsafe { SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == n };
    until(|| has_rows(4));
    check_dpi(main, &[100, 108, 110]);
    let hook = unsafe {
        SetWindowsHookExW(
            WH_GETMESSAGE,
            Some(keys),
            std::ptr::null_mut(),
            GetWindowThreadProcessId(main, std::ptr::null_mut()),
        )
    };
    assert!(!hook.is_null());
    press(edit, VK_F1, false);
    until(|| text(get(panel(), 308)).contains("ext:xlsx"));
    check_dpi(panel(), &[302, 308, 307]);
    close_panel();
    set(edit, "size:broken");
    until(|| has_rows(0) && text(status).contains("예)"));
    set(edit, f.0.join("파일").to_str().unwrap());
    until(|| has_rows(4));
    let q = "ㅂㄱㅅ 2026 -임시";
    set(edit, q);
    until(|| has_rows(1));
    unsafe {
        SendMessageW(get(main, 102), BM_CLICK, 0, 0);
        let mut click = NMLISTVIEW::default();
        click.hdr.hwndFrom = list;
        click.hdr.idFrom = 108;
        click.hdr.code = LVN_COLUMNCLICK;
        click.iSubItem = 0;
        SendMessageW(main, WM_NOTIFY, 108, &click as *const _ as isize);
    }
    press(edit, b'D' as u16, true);
    let saved = data.join("bookmarks.json");
    until(|| saved.is_file());
    let saved_query =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&saved).unwrap()).unwrap();
    assert_eq!(saved_query()[0]["query"], q);
    assert_eq!(saved_query()[0]["options"]["sort"], "Name");
    assert_eq!(saved_query()[0]["options"]["match_path"], true);
    unsafe {
        SendMessageW(get(main, 102), BM_CLICK, 0, 0);
    }
    set(edit, "");
    until(|| has_rows(4));
    press(edit, b'B' as u16, true);
    until(|| text(get(panel(), 303)) == q);
    set(get(panel(), 303), "월간 파일");
    press(get(panel(), 303), VK_RETURN, false);
    until(|| saved_query()[0]["title"] == "월간 파일");
    press(get(panel(), 301), VK_RETURN, false);
    until(|| panel().is_null() && text(edit) == q && has_rows(1));
    assert_ne!(
        unsafe { SendMessageW(get(main, 102), BM_GETCHECK, 0, 0) },
        0
    );
    let preview = || unsafe {
        let item = LVITEMW {
            state: LVIS_SELECTED | LVIS_FOCUSED,
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            ..std::mem::zeroed()
        };
        assert_ne!(
            SendMessageW(list, LVM_SETITEMSTATE, 0, &item as *const _ as isize),
            0
        );
        if std::env::var_os("HYPERFINDER_TEST_REVEAL").is_some() && text(edit) == q {
            check_explorer(list, &f.0.join("파일").join("2026 월간 보고서.txt"));
        }
        press(list, VK_SPACE, false);
        until(|| !panel().is_null() && !get(panel(), 308).is_null());
    };
    preview();
    until(|| text(get(panel(), 308)).contains("두 번째 줄"));
    press(get(panel(), 308), VK_SPACE, false);
    until(|| panel().is_null());
    for (query, photo) in [("사진", true), ("안내.pdf", false)] {
        set(edit, "");
        until(|| has_rows(4));
        set(edit, query);
        until(|| has_rows(1));
        preview();
        if photo {
            until(|| unsafe { IsWindowVisible(get(panel(), 310)) != 0 });
        } else {
            until(|| text(get(panel(), 308)).contains("파일 정보만"));
        }
        close_panel();
        assert_ne!(unsafe { IsWindowVisible(main) }, 0);
    }
    press(edit, b'B' as u16, true);
    until(|| text(get(panel(), 303)) == "월간 파일");
    unsafe {
        PostMessageW(get(panel(), 306), BM_CLICK, 0, 0);
    }
    until(|| !find_own_window("#32770").is_null());
    unsafe {
        PostMessageW(find_own_window("#32770"), WM_COMMAND, IDYES as usize, 0);
    }
    until(|| saved_query() == serde_json::json!([]));
    close_panel();
    press(edit, VK_ESCAPE, false);
    until(|| unsafe { IsWindowVisible(main) == 0 });
    unsafe {
        assert_ne!(UnhookWindowsHookEx(hook), 0);
        PostMessageW(main, WM_APP + 4, 0, 0);
    }
    ui.join().unwrap().unwrap();
}
