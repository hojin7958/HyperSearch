#![cfg(windows)]

use quickfind::{cache, indexer, native_app, settings::Settings};
use std::{
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::MapWindowPoints,
    UI::{Controls::*, WindowsAndMessaging::*},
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

#[test]
fn settings_save_exclusions_filter_cached_rows_and_preserve_cancelled_removal() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "hyperfinder-settings-{}-{unique}",
        std::process::id()
    )));
    let root = fixture.0.join("검색 폴더");
    let excluded = root.join("제외 폴더");
    let sibling = root.join("제외 폴더2");
    let data = fixture.0.join("data");
    std::fs::create_dir_all(excluded.join("하위")).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(excluded.join("하위\\hidden.xlsx"), b"hidden").unwrap();
    std::fs::write(sibling.join("visible.xlsx"), b"visible").unwrap();
    std::fs::write(root.join("keep.txt"), b"keep").unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        hotkey: "Ctrl+Alt+Shift+F24".into(),
        fast_index: false,
        ..Settings::default()
    };
    let index = indexer::scan(&settings.roots, &AtomicBool::new(false), |_| {}).unwrap();
    assert_eq!(index.len(), 6);
    cache::save(&data.join("index.bin"), &index).unwrap();
    // This integration test is a separate process; its app thread only uses
    // this private directory and does not acquire the user's GUI instance lock.
    unsafe {
        std::env::set_var("QUICKFIND_DATA_DIR", &data);
    }
    let ui = std::thread::spawn(move || native_app::run(settings));
    // A top-level HWND becomes discoverable before WM_CREATE has finished
    // creating its children. Wait for the populated list, not just the HWND.
    until(|| {
        let main = find_own_window("QuickFind.MainWindow");
        let list = unsafe { GetDlgItem(main, 108) };
        !list.is_null() && unsafe { SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 6 }
    });
    let main = find_own_window("QuickFind.MainWindow");
    let list = unsafe { GetDlgItem(main, 108) };
    assert!(text(main).contains("*파일명*.xlsx"));
    // The new clear control must remain a real, named button. Its edit should
    // be undoable, and invalid regexes should not masquerade as zero matches.
    unsafe {
        let edit = GetDlgItem(main, 100);
        let clear = GetDlgItem(main, 111);
        let status = GetDlgItem(main, 110);
        let regex = GetDlgItem(main, 101);
        assert_eq!(text(clear), "검색어 지우기");
        assert_eq!(IsWindowVisible(clear), 0);
        SendMessageW(edit, WM_SETTEXT, 0, wide("keep").as_ptr() as isize);
        until(|| SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 1);
        assert_ne!(IsWindowVisible(clear), 0);
        assert!(text(status).contains("1 / 6개"));
        SendMessageW(clear, BM_CLICK, 0, 0);
        until(|| SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 6);
        assert!(text(edit).is_empty());
        assert_eq!(IsWindowVisible(clear), 0);
        assert_ne!(SendMessageW(edit, EM_CANUNDO, 0, 0), 0);
        assert_ne!(SendMessageW(edit, WM_UNDO, 0, 0), 0);
        until(|| SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 1);
        assert_eq!(text(edit), "keep");
        SendMessageW(edit, WM_SETTEXT, 0, wide("[").as_ptr() as isize);
        until(|| text(status).starts_with("검색 결과 없음"));
        SendMessageW(regex, BM_CLICK, 0, 0);
        until(|| text(status).starts_with("정규식 오류"));
        assert!(text(status).contains("대괄호"));
        SendMessageW(regex, BM_CLICK, 0, 0);
        SendMessageW(clear, BM_CLICK, 0, 0);
        until(|| SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 6);
        assert!(!text(status).contains("오류"));
    }
    // Drive the same DPI-change message used when a window crosses monitors.
    // The real controls must leave space for the edit and keep both index actions reachable.
    unsafe {
        let mut original = RECT::default();
        GetWindowRect(main, &mut original);
        let original_dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(main);
        for dpi in [96, 144, 192] {
            for (width, compact) in [(580, true), (1150, false)] {
                let rect = RECT {
                    left: original.left,
                    top: original.top,
                    right: original.left + width * dpi / 96,
                    bottom: original.top + 400 * dpi / 96,
                };
                SendMessageW(
                    main,
                    WM_DPICHANGED,
                    (dpi | dpi << 16) as usize,
                    &rect as *const _ as isize,
                );
                for (id, visible) in [(105, !compact), (107, !compact), (109, compact)] {
                    assert_eq!(
                        IsWindowVisible(GetDlgItem(main, id)) != 0,
                        visible,
                        "dpi={dpi} id={id}"
                    );
                }
                if !compact {
                    let columns: Vec<_> = (0..5)
                        .map(|i| SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) as i32)
                        .collect();
                    let mut client = RECT::default();
                    GetClientRect(list, &mut client);
                    let spare = client.right - columns.iter().sum::<i32>();
                    assert!(
                        (0..=30 * dpi / 96).contains(&spare),
                        "table width {columns:?}, spare={spare}, dpi={dpi}"
                    );
                    assert!(columns[0] >= 200 * dpi / 96 && columns[1] >= 240 * dpi / 96);
                    assert!(columns[3] >= 130 * dpi / 96 && columns[3] == columns[4]);
                }
                let mut edit = RECT::default();
                GetWindowRect(GetDlgItem(main, 100), &mut edit);
                assert!(edit.right - edit.left >= 145 * dpi / 96);
                let mut table = RECT::default();
                GetWindowRect(list, &mut table);
                let mut first_bottom = i32::MIN;
                let mut prev = RECT::default();
                for id in [207, 104, 105, 107, 109, 106, 101, 102, 103] {
                    let hwnd = GetDlgItem(main, id);
                    if IsWindowVisible(hwnd) == 0 {
                        continue;
                    }
                    let mut rect = RECT::default();
                    GetWindowRect(hwnd, &mut rect);
                    if (101..=103).contains(&id) {
                        assert!(rect.top >= first_bottom && rect.bottom <= table.top);
                    } else {
                        first_bottom = first_bottom.max(rect.bottom);
                    }
                    if !matches!(id, 207 | 101) {
                        assert!(rect.left >= prev.right, "overlap at {dpi} dpi, id={id}");
                    }
                    prev = rect;
                }
            }
        }
        SendMessageW(
            main,
            WM_DPICHANGED,
            (original_dpi | original_dpi << 16) as usize,
            &original as *const _ as isize,
        );
    }
    unsafe {
        SendMessageW(main, WM_COMMAND, 106, 0);
    }
    let dialog = find_own_window("QuickFind.SettingsWindow");
    assert!(!dialog.is_null());
    let excluded_list = unsafe { GetDlgItem(dialog, 220) };
    let roots_list = unsafe { GetDlgItem(dialog, 202) };
    let auto_release = unsafe { GetDlgItem(dialog, 224) };
    assert_eq!(unsafe { SendMessageW(auto_release, BM_GETCHECK, 0, 0) }, 1);
    assert!(text(unsafe { GetDlgItem(dialog, 225) }).contains(quickfind::updater::VERSION));
    let release_button = unsafe { GetDlgItem(dialog, 230) };
    assert_eq!(text(release_button), "업데이트 확인");
    let mut class = [0u16; 64];
    let count = unsafe { GetClassNameW(release_button, class.as_mut_ptr(), class.len() as i32) };
    assert_eq!(String::from_utf16_lossy(&class[..count as usize]), "Button");
    assert_eq!(
        text(unsafe { GetDlgItem(dialog, 223) }),
        "제외 폴더 (하위 항목 포함)"
    );
    assert_eq!(unsafe { SendMessageW(excluded_list, LB_GETCOUNT, 0, 0) }, 0);
    let mut roots_rect: RECT = unsafe { std::mem::zeroed() };
    let mut excluded_rect: RECT = unsafe { std::mem::zeroed() };
    let mut save_rect: RECT = unsafe { std::mem::zeroed() };
    let mut client: RECT = unsafe { std::mem::zeroed() };
    let mut update_rect: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(roots_list, &mut roots_rect);
        GetWindowRect(excluded_list, &mut excluded_rect);
        GetWindowRect(GetDlgItem(dialog, 200), &mut save_rect);
        GetWindowRect(release_button, &mut update_rect);
        GetClientRect(dialog, &mut client);
        MapWindowPoints(
            dialog,
            std::ptr::null_mut(),
            (&mut client as *mut RECT).cast(),
            2,
        );
    }
    assert!(roots_rect.bottom <= excluded_rect.top);
    assert!(save_rect.bottom <= client.bottom && save_rect.right <= client.right);
    assert!(update_rect.bottom <= save_rect.top && update_rect.right <= client.right);
    let path = wide(&excluded.to_string_lossy());
    unsafe {
        SendMessageW(auto_release, BM_SETCHECK, 0, 0);
        SendMessageW(excluded_list, LB_ADDSTRING, 0, path.as_ptr() as isize);
        SendMessageW(dialog, WM_COMMAND, 200, 0);
    }
    until(|| find_own_window("QuickFind.SettingsWindow").is_null());
    until(|| unsafe { SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 3 });
    let saved: Settings =
        serde_json::from_slice(&std::fs::read(data.join("settings.json")).unwrap()).unwrap();
    assert_eq!(saved.excluded_folders, [excluded.clone()]);
    assert_eq!(saved.font_size, 9.0);
    assert_eq!(
        saved.column_widths,
        Settings::default().column_widths,
        "auto-fitted widths must not replace manual preferences"
    );
    assert!(!saved.check_updates_on_startup);
    let cached = cache::load_with_exclusions(
        &data.join("index.bin"),
        &[root.clone()],
        &[excluded.clone()],
    )
    .unwrap();
    assert_eq!(cached.len(), 3);
    assert!(
        cached
            .entries
            .iter()
            .any(|entry| entry.name == "visible.xlsx")
    );
    assert!(cache::load_with_exclusions(&data.join("index.bin"), &[root], &[]).is_err());
    // Removing a list item then closing without Save leaves the stored scope.
    unsafe {
        SendMessageW(main, WM_COMMAND, 106, 0);
    }
    let dialog = find_own_window("QuickFind.SettingsWindow");
    let excluded_list = unsafe { GetDlgItem(dialog, 220) };
    assert_eq!(unsafe { SendMessageW(excluded_list, LB_GETCOUNT, 0, 0) }, 1);
    unsafe {
        SendMessageW(excluded_list, LB_SETSEL, 1, 0);
        SendMessageW(dialog, WM_COMMAND, 222, 0);
    }
    assert_eq!(unsafe { SendMessageW(excluded_list, LB_GETCOUNT, 0, 0) }, 0);
    unsafe {
        SendMessageW(dialog, WM_CLOSE, 0, 0);
        PostMessageW(main, WM_APP + 4, 0, 0);
    }
    until(|| ui.is_finished());
    ui.join().unwrap().unwrap();
    let saved: Settings =
        serde_json::from_slice(&std::fs::read(data.join("settings.json")).unwrap()).unwrap();
    assert_eq!(saved.excluded_folders, [excluded]);
    assert!(std::fs::read(fixture.0.join("검색 폴더\\제외 폴더\\하위\\hidden.xlsx")).is_ok());
}
