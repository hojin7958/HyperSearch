#![cfg(windows)]

use quickfind::{
    cache,
    engine::{SearchEngine, SearchOptions},
    native_app,
    settings::Settings,
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::*,
    UI::{Controls::LVM_GETITEMCOUNT, WindowsAndMessaging::*},
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn own_window() -> HWND {
    let mut previous = std::ptr::null_mut();
    loop {
        let hwnd = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                previous,
                wide("QuickFind.MainWindow").as_ptr(),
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
fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> usize {
    let mut result = 0;
    assert_ne!(
        unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                w,
                l,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                10000,
                &mut result,
            )
        },
        0
    );
    result
}
fn text(hwnd: HWND) -> String {
    let mut buffer = [0u16; 1024];
    let count = send(hwnd, WM_GETTEXT, buffer.len(), buffer.as_mut_ptr() as isize);
    String::from_utf16_lossy(&buffer[..count])
}
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let window = own_window();
        if !window.is_null() {
            unsafe {
                PostMessageW(window, WM_APP + 4, 0, 0);
            }
        }
        if let Ok(path) = self.0.canonicalize() {
            assert!(path.starts_with(std::env::temp_dir().canonicalize().unwrap()));
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

// Keep the real row, folder and name tables but listen for file changes in
// an empty private directory. A C: watcher would feed unrelated live changes
// (including the test reports themselves) into the fixed comparison.
fn stage_snapshot(source: &std::path::Path, data: &std::path::Path, settings: &mut Settings) {
    let mut index = cache::load(source, &settings.roots).unwrap();
    let watched = data.join("watched");
    std::fs::create_dir(&watched).unwrap();
    // Service snapshots exclude the indexer and settings directories. Keep
    // that metadata in sync or a cold cache miss launches an unrelated scan.
    settings.excluded_folders = index.excluded_folders.iter().map(PathBuf::from).collect();
    index.roots = vec![watched.to_string_lossy().into_owned()];
    settings.roots = vec![watched];
    cache::save(&data.join("index.bin"), &index).unwrap();
}

#[test]
#[ignore = "opt-in visible startup profile using a read-only copy of the user's cache"]
fn actual_cache_visible_startup() {
    let source = PathBuf::from(
        std::env::var_os("HYPERFINDER_STARTUP_SNAPSHOT_DIR").expect("snapshot directory required"),
    );
    let mut settings: Settings =
        serde_json::from_slice(&std::fs::read(source.join("settings.snapshot.json")).unwrap())
            .unwrap();
    // Isolate cached-list startup from elevation/USN replay. Personal settings
    // and cache are never changed; replay timings come from the actual helper report.
    settings.fast_index = false;
    settings.check_updates_on_startup = false;
    settings.hotkey = "Ctrl+Alt+Shift+F21".into();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "hyperfinder-startup-{}-{unique}",
        std::process::id()
    )));
    std::fs::create_dir_all(&fixture.0).unwrap();
    let data = fixture.0.join("data");
    std::fs::create_dir(&data).unwrap();
    stage_snapshot(&source.join("index.snapshot.bin"), &data, &mut settings);
    let index = cache::load(&data.join("index.bin"), &settings.roots).unwrap();
    let entries = index.len();
    let folders = index.folders.len();
    let expected = SearchEngine::new(Arc::new(index))
        .search(
            &settings.query,
            &SearchOptions {
                mode: settings.mode,
                match_path: settings.match_path,
                case_sensitive: settings.case_sensitive,
                kind: settings.kind,
                sort: settings.sort,
                descending: settings.descending,
            },
        )
        .unwrap()
        .rows
        .len();
    let query_length = settings.query.chars().count();
    unsafe {
        std::env::set_var("QUICKFIND_DATA_DIR", &data);
    }
    let start = Instant::now();
    let ui = std::thread::spawn(move || native_app::run(settings));
    let mut first_window_ms = None;
    let mut max_message = Duration::ZERO;
    let mut probes = 0;
    let mut last_state = String::new();
    let window = loop {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "startup timed out: {last_state}"
        );
        let window = own_window();
        let status = unsafe { GetDlgItem(window, 110) };
        let list = unsafe { GetDlgItem(window, 108) };
        if !status.is_null() && !list.is_null() && unsafe { IsWindowVisible(window) } != 0 {
            first_window_ms.get_or_insert(start.elapsed().as_secs_f64() * 1000.0);
            let probe = Instant::now();
            send(window, WM_NULL, 0, 0);
            max_message = max_message.max(probe.elapsed());
            probes += 1;
            let status_text = text(status);
            let rows = send(list, LVM_GETITEMCOUNT, 0, 0);
            last_state = format!("rows={rows}, expected={expected}, status={status_text}");
            if rows == expected
                && status_text
                    .replace(',', "")
                    .contains(&format!("/ {entries}개"))
                && !status_text.contains("검색 중")
            {
                unsafe {
                    UpdateWindow(list);
                    GdiFlush();
                }
                break window;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let first_results_ms = start.elapsed().as_secs_f64() * 1000.0;
    let list = unsafe { GetDlgItem(window, 108) };
    let mut paints = Vec::new();
    for _ in 0..10 {
        let painted = Instant::now();
        unsafe {
            RedrawWindow(
                list,
                std::ptr::null(),
                std::ptr::null_mut(),
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN,
            );
        }
        send(window, WM_NULL, 0, 0);
        paints.push(painted.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_millis(20));
    }
    let report = serde_json::json!({"entries": entries, "folders": folders, "query_length": query_length,
        "matches": expected, "first_window_ms": first_window_ms, "first_results_ms": first_results_ms,
        "max_wm_null_ms": max_message.as_secs_f64()*1000.0, "paint_roundtrip_ms": paints, "message_probes": probes,
        "warm_file_cache": true, "automatic_usn_sync_in_this_profile": false, "visible_window": true});
    println!("startup profile: {report}");
    if let Some(output) = std::env::var_os("HYPERFINDER_STARTUP_PROFILE_OUT") {
        std::fs::write(output, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    unsafe {
        PostMessageW(window, WM_APP + 4, 0, 0);
    }
    let closing = Instant::now();
    while !ui.is_finished() {
        assert!(closing.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(10));
    }
    ui.join().unwrap().unwrap();
}

#[test]
#[ignore = "interactive release comparison on a fixed local C: snapshot"]
fn interactive_input_to_paint() {
    use quickfind::engine::{SearchMode, SortField};
    use std::collections::BTreeMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use windows_sys::Win32::{
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::GetCurrentProcess,
        },
        UI::Controls::*,
    };
    fn private_bytes() -> usize {
        unsafe {
            let mut info = PROCESS_MEMORY_COUNTERS_EX::default();
            let len = size_of_val(&info) as u32;
            assert_ne!(
                K32GetProcessMemoryInfo(
                    GetCurrentProcess(),
                    (&mut info as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                    len
                ),
                0
            );
            info.PrivateUsage
        }
    }
    fn cell(list: HWND, subitem: i32) -> String {
        let mut buf = [0u16; 1024];
        let mut item = LVITEMW {
            iSubItem: subitem,
            pszText: buf.as_mut_ptr(),
            cchTextMax: buf.len() as i32,
            ..Default::default()
        };
        let n = send(list, LVM_GETITEMTEXTW, 0, &mut item as *mut _ as isize);
        String::from_utf16_lossy(&buf[..n])
    }
    let cache_path = PathBuf::from(std::env::var_os("HYPERFINDER_PROFILE_CACHE").unwrap());
    let output = PathBuf::from(std::env::var_os("HYPERFINDER_PROFILE_OUT").unwrap());
    let oracle = PathBuf::from(std::env::var_os("HYPERFINDER_PROFILE_ORACLE").unwrap());
    let queries = [
        "",
        "r",
        "re",
        "rep",
        "repo",
        "report",
        "s",
        "보",
        "보고",
        "보고서",
        "*.pdf",
    ];
    let mut expected: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    if !oracle.exists() {
        let verified = SearchEngine::new(Arc::new(
            cache::load(&cache_path, &[r"C:\".into()]).unwrap(),
        ));
        for q in queries {
            for desc in [true, false] {
                let opts = SearchOptions {
                    descending: desc,
                    mode: if q.contains('*') {
                        SearchMode::Wildcard
                    } else {
                        SearchMode::Plain
                    },
                    ..Default::default()
                };
                let r = verified.search(q, &opts).unwrap();
                let mut h = DefaultHasher::new();
                if let Some(&id) = r.rows.first() {
                    verified.index().entry(id as usize).name.hash(&mut h);
                    verified.index().parent_path(id as usize).hash(&mut h);
                }
                expected.insert(format!("{q}/{desc}"), (r.rows.len(), h.finish()));
            }
        }
        std::fs::write(&oracle, serde_json::to_vec(&expected).unwrap()).unwrap();
        return;
    }
    expected = serde_json::from_slice(&std::fs::read(oracle).unwrap()).unwrap();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "hyperfinder-interactive-{}-{}",
        std::process::id(),
        quickfind::resident::now()
    )));
    std::fs::create_dir(&fixture.0).unwrap();
    unsafe { std::env::set_var("QUICKFIND_DATA_DIR", &fixture.0) };
    let mut settings = Settings {
        roots: vec![r"C:\".into()],
        query: String::new(),
        sort: SortField::Modified,
        descending: true,
        fast_index: false,
        check_updates_on_startup: false,
        hotkey: "Ctrl+Alt+Shift+F22".into(),
        ..Default::default()
    };
    stage_snapshot(&cache_path, &fixture.0, &mut settings);
    let start = Instant::now();
    let ui = std::thread::spawn(move || native_app::run(settings));
    let deadline = Instant::now() + Duration::from_secs(45);
    let w = loop {
        let w = own_window();
        if !w.is_null() && unsafe { IsWindowVisible(w) } != 0 {
            break w;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    let list = unsafe { GetDlgItem(w, 108) };
    let edit = unsafe { GetDlgItem(w, 100) };
    let status = unsafe { GetDlgItem(w, 110) };
    let wait = |q: &str, desc: bool| {
        let (count, hash) = expected[&format!("{q}/{desc}")];
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            if send(list, LVM_GETITEMCOUNT, 0, 0) == count {
                let mut h = DefaultHasher::new();
                if count > 0 {
                    cell(list, 0).hash(&mut h);
                    cell(list, 1).hash(&mut h);
                }
                if h.finish() == hash {
                    unsafe {
                        UpdateWindow(list);
                        GdiFlush();
                    }
                    break;
                }
            }
            assert!(
                Instant::now() < until,
                "result mismatch for {q}/{desc} '{}', expected {count}",
                text(status)
            );
            std::thread::yield_now();
        }
    };
    wait("", true);
    let startup = start.elapsed().as_secs_f64() * 1000.;
    // Match the external Private Bytes samples to interactive work only.
    // Initial fixture preparation and initial index loading have their own peaks.
    let utc_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let interactive_start = utc_ms();
    let initial_private_bytes = private_bytes();
    let mut samples: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let mut memory = Vec::new();
    let edit_query = |q: &str| {
        let v = wide(q);
        send(edit, WM_SETTEXT, 0, v.as_ptr() as isize);
    };
    for round in 0..24 {
        for (category, q) in [
            ("typing", "r"),
            ("typing", "re"),
            ("typing", "rep"),
            ("typing", "repo"),
            ("backspace", "rep"),
            ("backspace", "re"),
            ("clear", ""),
            ("typing", "보"),
            ("typing", "보고"),
            ("typing", "보고서"),
            ("backspace", "보고"),
        ] {
            let t = Instant::now();
            edit_query(q);
            wait(q, true);
            samples
                .entry(match (round, category) {
                    (0, "typing") => "cold",
                    (0, _) => "first_return",
                    _ => category,
                })
                .or_default()
                .push(t.elapsed().as_secs_f64() * 1000.);
        }
        edit_query("r");
        edit_query("re");
        let t = Instant::now();
        edit_query("report");
        wait("report", true);
        samples
            .entry(if round == 0 { "first_burst" } else { "burst" })
            .or_default()
            .push(t.elapsed().as_secs_f64() * 1000.);
        edit_query("");
        wait("", true);
        for desc in [false, true] {
            let mut note = NMLISTVIEW::default();
            note.hdr.hwndFrom = list;
            note.hdr.idFrom = 108;
            note.hdr.code = LVN_COLUMNCLICK;
            note.iSubItem = 4;
            let t = Instant::now();
            send(w, WM_NOTIFY, 108, &note as *const _ as isize);
            wait("", desc);
            samples
                .entry("direction")
                .or_default()
                .push(t.elapsed().as_secs_f64() * 1000.);
        }
        memory.push(private_bytes());
    }
    // Measure a second uncached single letter separately so it cannot affect
    // the history or timing of the 24 comparative typing cycles.
    let t = Instant::now();
    edit_query("s");
    wait("s", true);
    let first_s = t.elapsed().as_secs_f64() * 1000.;
    let report = serde_json::json!({
        "startup": startup,
        "interactive_utc_ms": [interactive_start, utc_ms()],
        "initial_private_bytes": initial_private_bytes,
        "first_r": samples["cold"][0],
        "first_s": first_s,
        "samples": samples,
        "private_bytes_after_cycles": memory,
    });
    std::fs::write(output, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    unsafe {
        PostMessageW(w, WM_APP + 4, 0, 0);
    }
    ui.join().unwrap().unwrap();
}
