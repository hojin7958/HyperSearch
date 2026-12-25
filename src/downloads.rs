//! Keep direct files in the user's Downloads folder searchable during a service checkpoint.
use crate::{
    exclusions::FolderExclusions,
    model::{Entry, Index},
    settings::Settings,
};
use notify::{EventKind, RecursiveMode, Watcher};
use std::{
    collections::{HashMap, HashSet},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::Shell::FOLDERID_Downloads;

pub(crate) struct DownloadFolder {
    latest: Arc<Mutex<Option<Arc<Listing>>>>,
    stopped: Arc<AtomicBool>,
    wake: mpsc::SyncSender<()>,
}

#[derive(Clone)]
pub(crate) struct Listing {
    path: PathBuf,
    files: Vec<Entry>,
}
impl Listing {
    fn file(name: String, info: &std::fs::Metadata) -> Entry {
        let timestamp =
            |ticks: u64| (ticks != 0).then(|| (ticks / 10_000_000) as i64 - 11_644_473_600);
        Entry {
            name,
            parent: 0,
            size: Some(info.len()),
            created: timestamp(info.creation_time()),
            modified: timestamp(info.last_write_time()),
            is_dir: false,
        }
    }

    fn read(path: &Path, excluded: &FolderExclusions) -> std::io::Result<Self> {
        let mut files = Vec::new();
        for item in std::fs::read_dir(path)? {
            let item = item?;
            if excluded.matches(&item.path()) {
                continue;
            }
            let info = item.metadata()?;
            if info.is_dir() {
                continue;
            }
            files.push(Self::file(
                item.file_name().to_string_lossy().into_owned(),
                &info,
            ));
        }
        files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            path: path.into(),
            files,
        })
    }

    fn patch(&self, paths: HashSet<PathBuf>, excluded: &FolderExclusions) -> Option<Self> {
        let mut next = self.clone();
        for path in paths {
            if path.parent() != Some(self.path.as_path()) {
                return None;
            }
            if excluded.matches(&path) {
                continue;
            }
            let name = path.file_name()?.to_str()?;
            let pos = next.files.binary_search_by(|e| e.name.as_str().cmp(name));
            let file = match std::fs::symlink_metadata(&path) {
                Ok(info) if !info.is_dir() => Some(Self::file(name.into(), &info)),
                Ok(_) => None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return None,
            };
            match (pos, file) {
                (Ok(i), Some(file)) => next.files[i] = file,
                (Err(i), Some(file)) => {
                    // A case-only rename can still resolve under both spellings.
                    let key = name.to_lowercase();
                    if next.files.iter().any(|e| e.name.to_lowercase() == key) {
                        return None;
                    }
                    next.files.insert(i, file);
                }
                (Ok(i), None) => {
                    next.files.remove(i);
                }
                _ => {}
            }
        }
        Some(next)
    }

    pub(crate) fn apply(&self, index: &mut Index) {
        let Some(parent) = index.folders.find_path(&self.path.to_string_lossy()) else {
            return;
        };
        let mut remaining: HashMap<_, _> =
            self.files.iter().map(|e| (e.name.as_str(), e)).collect();
        index.entries.retain_in_folder(parent, |entry| {
            if entry.is_dir {
                return true;
            }
            if remaining.get(entry.name).is_some_and(|file| {
                file.size == entry.size
                    && file.created == entry.created
                    && file.modified == entry.modified
            }) {
                remaining.remove(entry.name);
                return true;
            }
            // A rename can reach the service ahead of this listing. Resolve
            // only disagreements on disk, preserving rows on access errors.
            match std::fs::symlink_metadata(self.path.join(entry.name)) {
                Ok(info) => {
                    if info.is_dir() || remaining.contains_key(entry.name) {
                        return false;
                    }
                    let key = entry.name.to_lowercase();
                    !remaining.keys().any(|name| name.to_lowercase() == key)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => {
                    remaining.remove(entry.name);
                    true
                }
            }
        });
        for file in remaining.into_values() {
            if let Ok(info) = std::fs::symlink_metadata(self.path.join(&file.name))
                && !info.is_dir()
            {
                let mut entry = Self::file(file.name.clone(), &info);
                entry.parent = parent;
                index.entries.push(entry);
            }
        }
    }
}

impl DownloadFolder {
    pub(crate) fn for_settings(
        settings: &Settings,
        changed: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let path = crate::resident::known_folder(&FOLDERID_Downloads).ok()?;
        Self::watch(path, settings, changed)
    }
    fn watch(
        path: PathBuf,
        settings: &Settings,
        changed: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let included = FolderExclusions::new(&settings.roots);
        let excluded = FolderExclusions::new(&settings.excluded_folders);
        if !included.matches(&path) || excluded.matches(&path) {
            return None;
        }
        let latest = Arc::new(Mutex::new(None));
        let output = latest.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let cancel = stopped.clone();
        let (wake, changes) = mpsc::sync_channel(1);
        let signal = wake.clone();
        let pending = Arc::new(Mutex::new(Some(HashSet::new())));
        let inbox = pending.clone();
        std::thread::Builder::new()
            .name("download-folder".into())
            .spawn(move || {
                let Ok(mut watcher) =
                    notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                        if matches!(&event, Ok(e) if matches!(e.kind, EventKind::Access(_))) {
                            return;
                        }
                        crate::diagnostics::download_trace("notify", 0);
                        let mut batch = inbox.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(paths) = batch.as_mut() {
                            match event {
                                Ok(e)
                                    if !e.need_rescan()
                                        && !e.paths.is_empty()
                                        && !matches!(e.kind, EventKind::Any | EventKind::Other)
                                        && paths.len() + e.paths.len() <= 256 =>
                                {
                                    paths.extend(e.paths);
                                }
                                _ => *batch = None,
                            }
                        }
                        drop(batch);
                        let _ = signal.try_send(());
                    })
                else {
                    return;
                };
                if watcher.watch(&path, RecursiveMode::NonRecursive).is_err() {
                    return;
                }
                let mut next_scan = Instant::now();
                while !cancel.load(Ordering::Acquire) {
                    let batch = std::mem::replace(
                        &mut *pending.lock().unwrap_or_else(|e| e.into_inner()),
                        Some(HashSet::new()),
                    );
                    let previous: Option<Arc<Listing>> =
                        output.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let started = Instant::now();
                    let mut stage = "patch";
                    let listing = batch
                        .filter(|_| Instant::now() < next_scan)
                        .and_then(|paths| previous.as_ref()?.patch(paths, &excluded))
                        .or_else(|| {
                            stage = "scan";
                            next_scan = Instant::now() + Duration::from_secs(60);
                            Listing::read(&path, &excluded).ok()
                        })
                        .map(Arc::new);
                    crate::diagnostics::download_trace(
                        stage,
                        started.elapsed().as_micros() as usize,
                    );
                    let mut current = output.lock().unwrap_or_else(|p| p.into_inner());
                    let different = current.as_ref().map(|s: &Arc<Listing>| &s.files)
                        != listing.as_ref().map(|s| &s.files);
                    if different {
                        *current = listing;
                    }
                    drop(current);
                    if different && !cancel.load(Ordering::Acquire) {
                        changed();
                    }
                    // Reconcile occasionally if the folder itself was replaced
                    // and Windows stopped delivering changes on the old handle.
                    if changes
                        .recv_timeout(next_scan.saturating_duration_since(Instant::now()))
                        .is_ok()
                    {
                        std::thread::sleep(Duration::from_millis(5));
                        let _ = changes.try_recv();
                    }
                }
            })
            .ok()?;
        Some(Self {
            latest,
            stopped,
            wake,
        })
    }
    pub(crate) fn latest(&self) -> Option<Arc<Listing>> {
        self.latest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for DownloadFolder {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::AtomicBool,
        time::{Instant, SystemTime},
    };

    #[test]
    fn completed_download_replaces_the_temporary_name_even_with_a_stale_service_index() {
        let root = std::env::temp_dir().join(format!(
            "hyperfinder-download-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("downloads");
        let other = root.join("other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&other).unwrap();
        let temp = dir.join("Unconfirmed 42.crdownload");
        let final_file = dir.join("보고서.pdf");
        fs::write(&temp, b"fixture").unwrap();
        fs::write(other.join("Unconfirmed 42.crdownload"), b"other").unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            excluded_folders: vec![dir.join("excluded")],
            ..Default::default()
        };
        let mut base = crate::indexer::scan_with_exclusions(
            &settings.roots,
            &settings.excluded_folders,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        base.share();
        let watch = DownloadFolder::watch(dir.clone(), &settings, || {}).unwrap();
        let wait_for = |name: &str, exists: bool| {
            let start = Instant::now();
            loop {
                if let Some(list) = watch.latest() {
                    if list.files.iter().any(|f| f.name == name) == exists {
                        break list;
                    }
                }
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "directory change not delivered"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let stale = wait_for("Unconfirmed 42.crdownload", true);
        fs::rename(&temp, &final_file).unwrap();
        fs::write(dir.join("excluded"), b"skip").unwrap();
        let completed = wait_for("보고서.pdf", true);
        let mut view = base.clone();
        completed.apply(&mut view);
        stale.apply(&mut view);
        assert!(view.entries.iter().any(|e| e.name == "보고서.pdf"));
        assert_eq!(
            view.entries
                .iter()
                .filter(|e| e.name == "Unconfirmed 42.crdownload")
                .count(),
            1
        );
        completed.apply(&mut view);
        assert_eq!(
            view.entries
                .iter()
                .filter(|e| e.name == "보고서.pdf" && e.size == Some(7))
                .count(),
            1
        );
        assert_eq!(
            view.entries
                .iter()
                .filter(|e| e.name == "Unconfirmed 42.crdownload")
                .count(),
            1
        );
        assert!(!view.entries.iter().any(|e| e.name == "excluded"));
        fs::remove_file(final_file).unwrap();
        wait_for("보고서.pdf", false).apply(&mut view);
        assert!(!view.entries.iter().any(|e| e.name == "보고서.pdf"));
        assert!(
            DownloadFolder::watch(
                dir.clone(),
                &Settings {
                    excluded_folders: vec![dir.clone()],
                    ..settings
                },
                || {}
            )
            .is_none()
        );
        drop(watch);
        let owned = root.canonicalize().unwrap();
        assert_eq!(
            owned.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        fs::remove_dir_all(owned).unwrap();
    }
}
