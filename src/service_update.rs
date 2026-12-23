//! The elevated step only replaces the fixed image of an already registered
//! service. Never take an executable destination or a settings path from an
//! update plan. Normal upgrades preserve service configuration and checkpoints.
use super::*;
use crate::updater;
use semver::Version;
pub const UPGRADE_ARG: &str = "--upgrade-index-service";
pub const SYNC_ARG: &str = "--sync-installed-indexer";

fn binary_version(path: &Path) -> Option<Version> {
    let filename = wide(&path.to_string_lossy());
    unsafe {
        let size = GetFileVersionInfoSizeW(filename.as_ptr(), null_mut());
        if size == 0 || size > 2 * 1024 * 1024 {
            return None;
        }
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        if GetFileVersionInfoW(filename.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let (mut raw, mut length) = (null_mut(), 0);
        if VerQueryValueW(
            data.as_ptr().cast(),
            wide("\\").as_ptr(),
            &mut raw,
            &mut length,
        ) == 0
            || raw.is_null()
            || (length as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = raw.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        if info.dwSignature != 0xfeef04bd {
            return None;
        }
        Some(Version::new(
            (info.dwFileVersionMS >> 16) as u64,
            (info.dwFileVersionMS & 65535) as u64,
            (info.dwFileVersionLS >> 16) as u64,
        ))
    }
}
pub fn installed_version() -> Option<Version> {
    if !enabled_for_process()
        || std::env::var_os("QUICKFIND_RESIDENT_TEST_DIR").is_some()
        || !configured()
    {
        return None;
    }
    binary_version(&current_directory().ok()?.join("HyperfinderIndexer.exe"))
        .or_else(|| status().and_then(|s| Version::parse(&s.version).ok()))
}
fn newer(installed: &Version) -> bool {
    Version::parse(updater::VERSION).is_ok_and(|current| current > *installed)
}
pub fn needs_upgrade() -> bool {
    installed_version().is_some_and(|v| newer(&v))
}

pub fn sync_installed(expected: Option<&str>) -> Result<(), String> {
    if !enabled_for_process()
        || std::env::var_os("QUICKFIND_RESIDENT_TEST_DIR").is_some()
        || !configured()
    {
        return Ok(());
    }
    let old = installed_version().ok_or("등록된 인덱서의 버전을 읽을 수 없습니다.")?;
    if !newer(&old) {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&exe).map_err(|e| e.to_string())?;
    let sha = updater::sha256(&bytes);
    updater::verify(&bytes, expected.unwrap_or(&sha))?;
    let sid = owner_sid()?;
    let params = format!("{UPGRADE_ARG} {} {sha}", quote(&sid));
    request_upgrade(
        &old,
        || launch_elevated(&exe, &params, "인덱서 업데이트"),
        installed_version,
    )
}
fn request_upgrade(
    old: &Version,
    launch: impl FnOnce() -> Result<(), String>,
    read_version: impl FnOnce() -> Option<Version>,
) -> Result<(), String> {
    if !newer(old) {
        return Ok(());
    }
    launch().map_err(|e| format!("인덱서 업데이트 미완료 · 설정에서 다시 시도하세요. {e}"))?;
    if read_version().as_ref().map(ToString::to_string).as_deref() != Some(updater::VERSION) {
        return Err("인덱서 버전이 일치하지 않습니다. 설정에서 다시 시도하세요.".into());
    }
    Ok(())
}
trait ServiceControl {
    fn stop(&self) -> Result<(), String>;
    fn start(&self) -> Result<(), String>;
    fn check(&self) -> Result<(), String>;
}
struct Registered {
    name: String,
    dir: PathBuf,
    started: std::cell::Cell<u64>,
}
fn fresh_status(status: &Status, started: u64, at: u64) -> bool {
    status.running
        && status.version == updater::VERSION
        && matches!(status.phase.as_str(), "watching" | "saving")
        && status.error.is_none()
        && (started..=at).contains(&status.heartbeat)
        && at.saturating_sub(status.heartbeat) <= 30
}
impl ServiceControl for Registered {
    fn stop(&self) -> Result<(), String> {
        if service_state(&self.name) == Some(SERVICE_STOPPED) {
            return Ok(());
        }
        if service_state(&self.name) != Some(SERVICE_STOP_PENDING) {
            sc(&["stop".into(), self.name.clone()])?;
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60) {
            if service_state(&self.name) == Some(SERVICE_STOPPED) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("인덱서 종료 대기 시간이 초과되었습니다.".into())
    }
    fn start(&self) -> Result<(), String> {
        self.started.set(now());
        sc(&["start".into(), self.name.clone()])
    }
    fn check(&self) -> Result<(), String> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(90) {
            let state = service_state(&self.name);
            if state == Some(SERVICE_STOPPED) {
                return Err("새 인덱서가 중단되었습니다.".into());
            }
            if state == Some(SERVICE_RUNNING)
                && let Ok(status) = read_json::<Status>(&self.dir.join("status.json"))
                && fresh_status(&status, self.started.get(), now())
                && let Ok(m) = read_json::<Manifest>(&self.dir.join("current.json"))
                && m.index_path(&self.dir).is_file()
                && m.index_path(&self.dir).with_extension("ntfs.bin").is_file()
            {
                // Read the same generation the GUI is able to open. A
                // publication can race the check, so retry a transient failure.
                // load_view includes the delta and service-private exclusions.
                // Their counts and paths can differ from the public manifest.
                if load_view(&self.dir, &m, None).is_ok()
                    && service_state(&self.name) == Some(SERVICE_RUNNING)
                {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err("새 인덱서의 실행 상태와 인덱스 연결을 확인할 수 없습니다.".into())
    }
}
fn upgrade_binary(
    controller: &impl ServiceControl,
    target: &Path,
    payload: &Path,
    digest: &str,
) -> Result<(), String> {
    // Complete all possible checks before interrupting a healthy service.
    updater::verify(&std::fs::read(payload).map_err(|e| e.to_string())?, digest)?;
    if !target.is_file() {
        return Err("기존 인덱서가 없습니다.".into());
    }
    controller.stop()?;
    let backup = match updater::replace_binary(target, payload, digest) {
        Ok(path) => path,
        Err(e) => {
            controller
                .start()
                .map_err(|err| format!("{e} · 기존 서비스 재시작 실패 {err}"))?;
            return Err(e);
        }
    };
    if let Err(err) = controller.start().and_then(|_| controller.check()) {
        controller
            .stop()
            .map_err(|e| format!("{err} · 복원 전 중지 실패 {e} · 백업 {}", backup.display()))?;
        let failed = target.with_extension(format!("failed-{}.exe", unique()));
        // Preserve both binaries if Windows cannot complete the rollback.
        if unsafe {
            ReplaceFileW(
                wide(&target.to_string_lossy()).as_ptr(),
                wide(&backup.to_string_lossy()).as_ptr(),
                wide(&failed.to_string_lossy()).as_ptr(),
                0,
                null(),
                null(),
            )
        } == 0
        {
            if !target.exists() && backup.exists() {
                std::fs::rename(&backup, target).map_err(|e| format!("{err} · 복원 실패 {e}"))?;
            } else {
                return Err(format!("{err} · 복원 실패 · 백업 {}", backup.display()));
            }
        }
        controller
            .start()
            .map_err(|e| format!("{err} · 이전 서비스 재시작 실패 {e}"))?;
        return Err(format!("{err} · 이전 인덱서를 복원했습니다."));
    }
    Ok(())
}
pub fn upgrade_registered(sid: &str, digest: &str) -> Result<(), String> {
    let dir = directory(sid)?;
    let name = service_name(sid);
    if service_state(&name).is_none() {
        return Err("등록된 인덱서가 없습니다.".into());
    }
    let config: Config = read_json(&dir.join("service.json"))?;
    if config.owner != sid {
        return Err("인덱서 사용자 불일치".into());
    }
    let target = dir.join("HyperfinderIndexer.exe");
    use std::os::windows::fs::MetadataExt;
    for item in [
        dir.parent().ok_or("인덱서 경로 오류")?,
        dir.as_path(),
        target.as_path(),
    ] {
        if std::fs::symlink_metadata(item)
            .map_err(|e| e.to_string())?
            .file_attributes()
            & FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err("연결 경로의 인덱서를 교체할 수 없습니다.".into());
        }
    }
    let installed = binary_version(&target).ok_or("기존 인덱서 버전 오류")?;
    if !newer(&installed) {
        return Ok(());
    }
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    if binary_version(&source)
        .as_ref()
        .map(ToString::to_string)
        .as_deref()
        != Some(updater::VERSION)
    {
        return Err("업데이트 파일의 버전 불일치".into());
    }
    upgrade_binary(
        &Registered {
            name,
            dir,
            started: std::cell::Cell::new(0),
        },
        &target,
        &source,
        digest,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs,
    };
    #[test]
    fn activation_requires_a_healthy_heartbeat_from_the_new_process() {
        let mut s = Status {
            running: true,
            version: updater::VERSION.into(),
            phase: "watching".into(),
            heartbeat: 101,
            error: None,
        };
        assert!(fresh_status(&s, 100, 102));
        assert!(!fresh_status(&s, 102, 103));
        assert!(!fresh_status(&s, 100, 140));
        assert!(!fresh_status(&s, 100, 100));
        s.phase = "starting".into();
        assert!(!fresh_status(&s, 100, 102));
        s.phase = "saving".into();
        assert!(fresh_status(&s, 100, 102));
        s.error = Some("snapshot read failed".into());
        assert!(!fresh_status(&s, 100, 102));
        s.error = None;
        s.version = "0.4.1".into();
        assert!(!fresh_status(&s, 100, 102));
    }
    struct Local {
        calls: RefCell<Vec<&'static str>>,
        fail: Cell<&'static str>,
    }
    impl Local {
        fn call(&self, step: &'static str) -> Result<(), String> {
            self.calls.borrow_mut().push(step);
            if self.fail.get() == step {
                self.fail.set("");
                return Err(format!("fixture {step}"));
            }
            Ok(())
        }
    }
    impl ServiceControl for Local {
        fn stop(&self) -> Result<(), String> {
            self.call("stop")
        }
        fn start(&self) -> Result<(), String> {
            self.call("start")
        }
        fn check(&self) -> Result<(), String> {
            self.call("check")
        }
    }
    #[test]
    fn only_older_versions_request_one_elevation_and_cancellation_can_be_retried() {
        let old = Version::new(0, 4, 1);
        let this = Version::parse(updater::VERSION).unwrap();
        let launched = Cell::new(0);
        for installed in [&this, &Version::new(100, 0, 0)] {
            request_upgrade(installed, || panic!("unwanted prompt"), || None).unwrap();
        }
        let e = request_upgrade(
            &old,
            || {
                launched.set(launched.get() + 1);
                Err(elevation_error("indexer", ERROR_CANCELLED))
            },
            || panic!("cancelled"),
        )
        .unwrap_err();
        assert!(e.contains("다시 시도") && e.contains("승인이 취소"));
        assert_eq!(launched.get(), 1);
        assert!(request_upgrade(&old, || Ok(()), || Some(old.clone())).is_err());
        request_upgrade(
            &old,
            || {
                launched.set(launched.get() + 1);
                Ok(())
            },
            || Some(this),
        )
        .unwrap();
        assert_eq!(launched.get(), 2);
    }

    // Exercise real filesystem replacement and restoration, without touching
    // the machine's service manager or any installed image.
    fn replay(fail: &'static str, real: bool) {
        let dir = std::env::temp_dir().join(format!(
            "hyperfinder-service-replay-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("HyperfinderIndexer.exe");
        let payload = dir.join("Hyperfinder.exe");
        if real {
            fs::copy(
                std::env::var_os("HYPERFINDER_OLD_INDEXER_COPY").unwrap(),
                &target,
            )
            .unwrap();
            fs::copy(
                std::env::var_os("HYPERFINDER_NEW_APP_COPY").unwrap(),
                &payload,
            )
            .unwrap();
            assert!(newer(&binary_version(&target).unwrap()));
            assert_eq!(
                binary_version(&payload).unwrap().to_string(),
                updater::VERSION
            );
        } else {
            fs::write(&target, b"previous").unwrap();
            let mut bytes = [0; 128];
            bytes[..2].copy_from_slice(b"MZ");
            bytes[60] = 64;
            bytes[64..70].copy_from_slice(b"PE\0\0\x64\x86");
            fs::write(&payload, bytes).unwrap();
        }
        let files = [
            "service.json",
            "settings.json",
            "bookmarks.json",
            "current.json",
            "snapshot-42.ntfs.bin",
            "snapshot-42.bin",
            "changes.json",
        ];
        for name in files {
            fs::write(dir.join(name), name.as_bytes()).unwrap();
        }
        let old = fs::read(&target).unwrap();
        let new = fs::read(&payload).unwrap();
        let digest = if fail == "hash" {
            "invalid".into()
        } else {
            updater::sha256(&new)
        };
        let fixture = Local {
            calls: RefCell::default(),
            fail: Cell::new(fail),
        };
        let lock = (fail == "locked").then(|| {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&target)
                .unwrap()
        });
        let result = upgrade_binary(&fixture, &target, &payload, &digest);
        drop(lock);
        let calls: &[&str] = match fail {
            "hash" => &[],
            "stop" => &["stop"],
            "locked" => &["stop", "start"],
            "start" => &["stop", "start", "stop", "start"],
            "check" => &["stop", "start", "check", "stop", "start"],
            _ => &["stop", "start", "check"],
        };
        assert_eq!(fixture.calls.borrow().as_slice(), calls, "{result:?}");
        assert_eq!(result.is_ok(), fail.is_empty(), "{result:?}");
        assert_eq!(
            fs::read(&target).unwrap(),
            if fail.is_empty() { &new } else { &old }.as_slice()
        );
        if fail.is_empty() {
            let backup = fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .find(|f| f.file_name().to_string_lossy().contains(".previous-"))
                .unwrap();
            assert_eq!(fs::read(backup.path()).unwrap(), old);
        }
        for name in files {
            assert_eq!(fs::read(dir.join(name)).unwrap(), name.as_bytes());
        }
        for entry in fs::read_dir(&dir).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn replace_verify_rollback_and_preserve_checkpoints() {
        for failure in ["hash", "stop", "start", "check", ""] {
            replay(failure, false);
        }
    }
    #[test]
    #[ignore = "requires local copies of old and new images, including a ten second file lock"]
    fn real_images_copy_lock_and_rollback() {
        for failure in ["locked", "check", "start", ""] {
            replay(failure, true);
        }
    }
}
