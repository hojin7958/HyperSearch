#![cfg(windows)]
use quickfind::{
    cache,
    model::{Entry, Index},
    native_app,
    resident::{Manifest, Status},
    settings::Settings,
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::{Controls::*, WindowsAndMessaging::*},
};
fn wide(v: &str) -> Vec<u16> {
    v.encode_utf16().chain(Some(0)).collect()
}
fn own_window() -> HWND {
    let mut previous = std::ptr::null_mut();
    loop {
        let window = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                previous,
                wide("QuickFind.MainWindow").as_ptr(),
                std::ptr::null(),
            )
        };
        if window.is_null() {
            return window;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
        }
        if pid == std::process::id() {
            return window;
        }
        previous = window;
    }
}
fn send(window: HWND, message: u32, w: usize, l: isize) -> usize {
    let mut result = 0;
    assert_ne!(
        unsafe {
            SendMessageTimeoutW(
                window,
                message,
                w,
                l,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                1000,
                &mut result,
            )
        },
        0,
        "UI unavailable: hwnd={window:p}, message={message}, error={}",
        unsafe { windows_sys::Win32::Foundation::GetLastError() }
    );
    result
}
fn until(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "resident update timed out"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}
fn first_name(list: HWND) -> String {
    let mut buffer = [0u16; 512];
    let mut item: LVITEMW = unsafe { std::mem::zeroed() };
    item.pszText = buffer.as_mut_ptr();
    item.cchTextMax = buffer.len() as i32;
    let count = send(
        list,
        LVM_GETITEMTEXTW,
        0,
        (&mut item as *mut LVITEMW) as isize,
    );
    String::from_utf16_lossy(&buffer[..count.min(buffer.len())])
}
fn json(path: &Path, value: &impl serde::Serialize) {
    std::fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}
fn publish(dir: &Path, root: &Path, generation: u128, names: &[&str]) {
    let mut index = Index::default();
    index.roots = vec![root.to_string_lossy().into_owned()];
    index.excluded_folders = vec![root.join("skip").to_string_lossy().into_owned()];
    index.folders.push(root.to_string_lossy().into_owned());
    for name in names {
        index.entries.push(Entry {
            name: (*name).into(),
            parent: 0,
            size: Some(5),
            created: Some(1),
            modified: Some(1),
            is_dir: false,
        });
    }
    let manifest = Manifest {
        generation,
        entries: names.len(),
        roots: vec![root.into()],
        excluded: vec![root.join("skip")],
        updated: quickfind::resident::now(),
        ..Manifest::default()
    };
    cache::save(&manifest.index_path(dir), &index).unwrap();
    json(&dir.join("current.json"), &manifest);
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
#[test]
fn service_snapshots_start_without_a_scan_and_refresh_while_hidden() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "hyperfinder-resident-{}-{}",
        std::process::id(),
        quickfind::resident::now()
    )));
    let root = fixture.0.join("files");
    let data = fixture.0.join("data");
    let service = fixture.0.join("service");
    for dir in [&root, &data, &service] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(root.join("must-not-be-scanned.txt"), b"fixture").unwrap();
    json(
        &service.join("status.json"),
        &Status {
            running: false,
            heartbeat: quickfind::resident::now(),
            phase: "watching".into(),
            error: None,
            version: env!("CARGO_PKG_VERSION").into(),
        },
    );
    publish(&service, &root, 1, &["from-service.txt"]);
    unsafe {
        std::env::set_var("QUICKFIND_DATA_DIR", &data);
        std::env::set_var("QUICKFIND_RESIDENT_TEST_DIR", &service);
    }
    let settings = Settings {
        roots: vec![root.clone()],
        excluded_folders: vec![root.join("skip")],
        fast_index: true,
        check_updates_on_startup: false,
        hotkey: "Ctrl+Alt+Shift+F22".into(),
        ..Settings::default()
    };
    settings.save().unwrap();
    let app = std::thread::spawn(move || native_app::run(settings).unwrap());
    until(|| !own_window().is_null());
    let window = own_window();
    until(|| unsafe { !GetDlgItem(window, 108).is_null() && !GetDlgItem(window, 100).is_null() });
    let list = unsafe { GetDlgItem(window, 108) };
    let query = unsafe { GetDlgItem(window, 100) };
    send(query, WM_SETTEXT, 0, wide("from-service").as_ptr() as isize);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == "from-service.txt");
    send(
        query,
        WM_SETTEXT,
        0,
        wide("must-not-be-scanned").as_ptr() as isize,
    );
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 0);
    send(window, WM_CLOSE, 0, 0);
    publish(&service, &root, 2, &["after-background.txt", "second.txt"]);
    json(
        &service.join("status.json"),
        &Status {
            running: true,
            heartbeat: quickfind::resident::now(),
            phase: "watching".into(),
            error: None,
            version: env!("CARGO_PKG_VERSION").into(),
        },
    );
    send(
        query,
        WM_SETTEXT,
        0,
        wide("after-background").as_ptr() as isize,
    );
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == "after-background.txt");
    let before = std::fs::metadata(service.join("snapshot-2.bin")).unwrap();
    let delta = quickfind::resident_delta::Delta {
        base: 2,
        revision: 3,
        updated: quickfind::resident::now(),
        changes: vec![
            quickfind::resident_delta::Change {
                path: root.join("second.txt").to_string_lossy().into_owned(),
                entry: None,
            },
            quickfind::resident_delta::Change {
                path: root.join("delta-only.txt").to_string_lossy().into_owned(),
                entry: Some(Entry {
                    name: "delta-only.txt".into(),
                    parent: 0,
                    size: Some(12),
                    created: Some(2),
                    modified: Some(3),
                    is_dir: false,
                }),
            },
        ],
        ..Default::default()
    };
    json(&service.join("changes.json"), &delta);
    send(query, WM_SETTEXT, 0, wide("delta-only").as_ptr() as isize);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == "delta-only.txt");
    // Keep the query in place across a browser-style rename.
    send(window, WM_APP + 3, 0, 0);
    send(query, WM_SETTEXT, 0, wide("report.pdf").as_ptr() as isize);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 0);
    let mut completed = delta.clone();
    completed.revision += 1;
    completed.changes.extend([
        quickfind::resident_delta::Change {
            path: root
                .join("report.crdownload")
                .to_string_lossy()
                .into_owned(),
            entry: None,
        },
        quickfind::resident_delta::Change {
            path: root.join("report.pdf").to_string_lossy().into_owned(),
            entry: Some(Entry {
                name: "report.pdf".into(),
                ..delta.changes[1].entry.clone().unwrap()
            }),
        },
    ]);
    let started = Instant::now();
    json(&service.join("changes.json"), &completed);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == "report.pdf");
    assert!(started.elapsed() < Duration::from_secs(1));
    // Empty queries otherwise use a two-second fallback poll. Two successive
    // atomic publications must each reach the visible list without user input.
    send(query, WM_SETTEXT, 0, wide("").as_ptr() as isize);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 3);
    for i in 1..=2 {
        let name = format!("publish-{i}.txt");
        completed.revision += 1;
        completed.changes.push(quickfind::resident_delta::Change {
            path: root.join(&name).to_string_lossy().into_owned(),
            entry: Some(Entry {
                name: name.clone(),
                modified: Some(2_000_000_000 + i as i64),
                ..delta.changes[1].entry.clone().unwrap()
            }),
        });
        let temp = service.join("changes.tmp");
        json(&temp, &completed);
        let started = Instant::now();
        std::fs::rename(temp, service.join("changes.json")).unwrap();
        until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 3 + i && first_name(list) == name);
        assert!(started.elapsed() < Duration::from_millis(1500));
    }
    assert_eq!(
        std::fs::metadata(service.join("snapshot-2.bin"))
            .unwrap()
            .modified()
            .unwrap(),
        before.modified().unwrap()
    );
    // Hold the service snapshot fixed. No polling of changes.json or directory
    // scans on startup can account for these rows.
    let quick_row = |expected: &str| {
        let start = Instant::now();
        until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == expected);
        assert!(start.elapsed() < Duration::from_secs(1), "{expected}");
    };
    let empty = || until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 0);
    // Restore only after Chrome's final rename, then type while the
    // replacement view is being prepared. The service is deliberately stale.
    send(window, WM_CLOSE, 0, 0);
    let temporary = root.join("Unconfirmed 17.crdownload");
    let download = root.join("다운로드 (1).txt");
    std::fs::write(&temporary, b"download").unwrap();
    std::fs::rename(&temporary, &download).unwrap();
    send(window, WM_APP + 3, 0, 0);
    for text in ["다", "다운", "다운로드", "다운로드 (1)"] {
        send(query, WM_SETTEXT, 0, wide(text).as_ptr() as isize);
    }
    quick_row("다운로드 (1).txt");
    std::fs::remove_file(download).unwrap();
    empty();
    send(query, WM_SETTEXT, 0, wide("live-saved").as_ptr() as isize);
    empty();
    let direct = root.join("live-saved.txt");
    std::fs::create_dir(root.join("skip")).unwrap();
    std::fs::write(root.join("skip/live-saved-excluded.txt"), b"private").unwrap();
    std::fs::write(&direct, b"new").unwrap();
    quick_row("live-saved.txt");
    let nested = root.join("새 폴더").join("하위");
    std::fs::create_dir_all(&nested).unwrap();
    let moved = nested.join("live-saved-이동.txt");
    std::fs::rename(&direct, &moved).unwrap();
    quick_row("live-saved-이동.txt");
    // A checkpoint started before this save must not replace the newer view.
    publish(
        &service,
        &root,
        3,
        &["live-saved.txt", "generation-three.txt"],
    );
    send(
        query,
        WM_SETTEXT,
        0,
        wide("generation-three").as_ptr() as isize,
    );
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && first_name(list) == "generation-three.txt");
    send(query, WM_SETTEXT, 0, wide("live-saved").as_ptr() as isize);
    quick_row("live-saved-이동.txt");
    std::fs::remove_file(&moved).unwrap();
    empty();
    let child = nested.join("live-saved-한글.txt");
    std::fs::write(&child, b"content").unwrap();
    quick_row("live-saved-한글.txt");
    std::fs::remove_file(child).unwrap();
    empty();
    for _ in 0..4 {
        send(window, WM_APP + 3, 0, 0);
        send(window, WM_CLOSE, 0, 0);
    }
    send(query, WM_SETTEXT, 0, wide("from-service").as_ptr() as isize);
    until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 0);
    assert!(
        !data.join("index.status.json").exists(),
        "legacy elevated indexer was launched"
    );
    assert!(
        !data.join("indexer-events.jsonl").exists()
            || !std::fs::read_to_string(data.join("indexer-events.jsonl"))
                .unwrap()
                .contains("watcher_update")
    );
    send(window, WM_APP + 4, 0, 0);
    app.join().unwrap();
    unsafe {
        std::env::remove_var("QUICKFIND_RESIDENT_TEST_DIR");
        std::env::remove_var("QUICKFIND_DATA_DIR");
    }
}
