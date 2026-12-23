//! Low-latency name notifications while the service is replaying or saving.
//! This is a bounded, disposable view. Only the USN service owns the durable index.
use crate::{
    exclusions::{FolderExclusions, path_key},
    model::{Entry, Index},
    resident_delta::{Change, apply_changes},
    settings::Settings,
};
use notify::{EventKind, RecursiveMode, Watcher, event::ModifyKind};
use std::{
    collections::{HashMap, HashSet},
    os::windows::fs::MetadataExt,
    path::{Component, PathBuf, Prefix},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 2048;
const BATCH: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Pending {
    revision: u64,
    paths: HashMap<String, (PathBuf, SystemTime)>,
}

#[derive(Clone, Default)]
pub(crate) struct Recent(Arc<Mutex<Pending>>);

impl Recent {
    pub(crate) fn revision(&self) -> u64 {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).revision
    }

    fn publish(&self, paths: HashMap<String, PathBuf>, lost: bool) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.revision += 1;
        let observed = SystemTime::now();
        // On overflow abandon speculative paths. The service keeps consuming
        // the journal independently, including while the window is closed.
        if lost
            || state.paths.len() + paths.len() > LIMIT
                && state.paths.len()
                    + paths
                        .keys()
                        .filter(|k| !state.paths.contains_key(*k))
                        .count()
                    > LIMIT
        {
            state.paths.clear();
        }
        if !lost {
            state
                .paths
                .extend(paths.into_iter().map(|(k, p)| (k, (p, observed))));
        }
    }

    // Always start from the unmodified service view. Re-check disk state on a
    // worker so an older checkpoint cannot resurrect a rename or hide a save.
    pub(crate) fn apply(
        &self,
        index: &mut Index,
        checkpoint: u128,
        stamp: Option<SystemTime>,
    ) -> Result<u64, String> {
        let (revision, paths) = {
            let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (state.revision, state.paths.clone())
        };
        if paths.is_empty() {
            return Ok(revision);
        }
        let mut by_parent = HashMap::<u32, HashMap<String, &str>>::new();
        let mut changes = HashMap::new();
        for (key, (path, _)) in &paths {
            let (Some(parent), Some(name)) =
                (path.parent(), path.file_name().and_then(|n| n.to_str()))
            else {
                continue;
            };
            let entry = match std::fs::symlink_metadata(path) {
                Ok(info) => {
                    let timestamp = |ticks: u64| {
                        (ticks != 0).then(|| (ticks / 10_000_000) as i64 - 11_644_473_600)
                    };
                    Some(Entry {
                        name: name.into(),
                        parent: 0,
                        size: (!info.is_dir()).then_some(info.len()),
                        created: timestamp(info.creation_time()),
                        modified: timestamp(info.last_write_time()),
                        is_dir: info.is_dir(),
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                // Access denied is not evidence of a deletion.
                Err(_) => continue,
            };
            if let Some(id) = index.folders.find_path(&parent.to_string_lossy()) {
                by_parent
                    .entry(id)
                    .or_default()
                    .insert(name.to_lowercase(), key);
            }
            changes.insert(
                key.as_str(),
                Change {
                    path: path.to_string_lossy().into_owned(),
                    entry,
                },
            );
        }
        let mut matched = HashSet::new();
        let mut present = HashSet::new();
        let mut removed_dirs = Vec::new();
        index
            .entries
            .visit_folder_rows(index.folders.len(), &by_parent, |_, row, names| {
                let Some(&key) = names.get(&row.name.to_lowercase()) else {
                    return;
                };
                present.insert(key);
                let change = &changes[key];
                if change.entry.as_ref().is_some_and(|e| {
                    e.name == row.name
                        && e.is_dir == row.is_dir
                        && (e.is_dir || e.size == row.size && e.modified == row.modified)
                }) {
                    matched.insert(key);
                } else if row.is_dir && change.entry.as_ref().is_none_or(|e| !e.is_dir) {
                    removed_dirs.push(change.path.clone());
                }
            });
        changes.retain(|key, c| {
            !matched.contains(key) && (c.entry.is_some() || present.contains(key))
        });
        {
            // Absence in an *older* snapshot does not confirm a deletion.
            // A checkpoint already in progress may still contain that name.
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.paths.retain(|key, (_, seen)| {
                let newer = stamp.is_some_and(|s| s > *seen)
                    || checkpoint
                        > seen
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos();
                !newer
                    || paths.get(key).is_none_or(|(_, t)| t != seen)
                    || changes.contains_key(key.as_str())
            });
        }
        remove_descendants(index, removed_dirs);
        apply_changes(index, &changes.into_values().collect::<Vec<_>>())?;
        Ok(revision)
    }
}

// Walk just the affected directory rows, using the shared parent lookup. Do
// not enumerate a moved tree from disk or traverse reparse points.
fn remove_descendants(index: &mut Index, roots: Vec<String>) {
    let mut folders = HashMap::new();
    let mut paths = roots;
    while !paths.is_empty() {
        let mut level = HashMap::new();
        for path in paths.drain(..) {
            if let Some(id) = index.folders.find_path(&path)
                && folders.insert(id, ()).is_none()
            {
                level.insert(id, path);
            }
        }
        index
            .entries
            .visit_folder_rows(index.folders.len(), &level, |_, row, parent| {
                if row.is_dir {
                    paths.push(format!("{parent}\\{}", row.name));
                }
            });
    }
    index
        .entries
        .retain_in_folders(index.folders.len(), &folders, |_, _| false);
}

pub(crate) struct LiveWatch {
    pub(crate) recent: Recent,
    stop: Arc<AtomicBool>,
    wake: mpsc::SyncSender<()>,
}

impl LiveWatch {
    pub(crate) fn start(settings: &Settings, changed: impl Fn() + Send + 'static) -> Option<Self> {
        let mut excluded = settings.excluded_folders.clone();
        excluded.push(crate::platform::local_data_dir());
        if let Ok(dir) = crate::resident::current_directory() {
            excluded.push(dir);
        }
        let excluded = FolderExclusions::new(&excluded);
        let included = FolderExclusions::new(&settings.roots);
        let roots: Vec<_> = settings.roots.iter().filter(|p| {
            p.is_absolute() && !excluded.matches(p)
                && matches!(p.components().next(), Some(Component::Prefix(c)) if matches!(c.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        }).cloned().collect();
        if roots.is_empty() {
            return None;
        }
        let recent = Recent::default();
        let output = recent.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let (wake, rx) = mpsc::sync_channel(1);
        let signal = wake.clone();
        std::thread::Builder::new()
            .name("recent-file-names".into())
            .spawn(move || {
                let inbox = Arc::new(Mutex::new(HashMap::new()));
                let lost = Arc::new(AtomicBool::new(false));
                while !cancelled.load(Ordering::Acquire) {
                    let buffer = inbox.clone();
                    let overflow = lost.clone();
                    let send = signal.clone();
                    let include = included.clone();
                    let exclude = excluded.clone();
                    let watcher =
                        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                            match event {
                                Ok(e)
                                    if !e.need_rescan()
                                        && !matches!(e.kind, EventKind::Any | EventKind::Other) =>
                                {
                                    if !matches!(
                                        e.kind,
                                        EventKind::Create(_)
                                            | EventKind::Remove(_)
                                            | EventKind::Modify(ModifyKind::Name(_))
                                    ) {
                                        return;
                                    }
                                    let mut pending =
                                        buffer.lock().unwrap_or_else(|e| e.into_inner());
                                    for path in e.paths {
                                        let key = path_key(&path);
                                        if !include.matches_key(&key)
                                            || exclude.matches_key(&key)
                                            || include.paths().contains(&key)
                                        {
                                            continue;
                                        }
                                        if pending.len() >= LIMIT && !pending.contains_key(&key) {
                                            overflow.store(true, Ordering::Release);
                                            break;
                                        }
                                        pending.insert(key, path);
                                    }
                                    if pending.is_empty() {
                                        return;
                                    }
                                }
                                _ => overflow.store(true, Ordering::Release),
                            }
                            let _ = send.try_send(());
                        });
                    let mut attached = 0;
                    let mut watcher = watcher.ok();
                    if let Some(w) = &mut watcher {
                        for root in &roots {
                            if w.watch(root, RecursiveMode::Recursive).is_ok() {
                                attached += 1;
                            }
                        }
                    }
                    let timeout = if attached == roots.len() {
                        Duration::from_secs(300)
                    } else {
                        Duration::from_secs(10)
                    };
                    while rx.recv_timeout(timeout).is_ok() && !cancelled.load(Ordering::Acquire) {
                        std::thread::sleep(BATCH);
                        let _ = rx.try_recv();
                        let paths =
                            std::mem::take(&mut *inbox.lock().unwrap_or_else(|e| e.into_inner()));
                        let overflow = lost.swap(false, Ordering::AcqRel);
                        if cancelled.load(Ordering::Acquire) {
                            return;
                        }
                        if !paths.is_empty() || overflow {
                            output.publish(paths, overflow);
                            changed();
                        }
                        if overflow {
                            break;
                        }
                    }
                }
            })
            .ok()?;
        Some(Self { recent, stop, wake })
    }
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_during_checkpoint_remains_hidden_until_service_confirms() {
        let root = std::env::temp_dir().join(format!("hf-absent-{}", std::process::id()));
        let dir = root.join("gone");
        assert!(!dir.exists());
        let recent = Recent::default();
        recent.publish(HashMap::from([(path_key(&dir), dir.clone())]), false);
        let mut empty = Index::default();
        empty.roots.push(root.to_string_lossy().into_owned());
        empty.folders.push(empty.roots[0].clone());
        recent.apply(&mut empty, 1, None).unwrap();
        // A stale publication contains both the removed folder and a child
        // that did not receive its own notification.
        let mut old = empty.clone();
        old.folders.push(dir.to_string_lossy().into_owned());
        for (name, parent, is_dir) in [("gone", 0, true), ("child.txt", 1, false)] {
            old.entries.push(Entry {
                name: name.into(),
                parent,
                is_dir,
                size: None,
                created: None,
                modified: None,
            });
        }
        old.share();
        let mut display = old.clone();
        recent.apply(&mut display, 2, None).unwrap();
        assert_eq!(display.len(), 0);
        assert_eq!(old.len(), 2);
        recent.apply(&mut empty, u128::MAX, None).unwrap();
        assert!(recent.0.lock().unwrap().paths.is_empty());
    }

    #[test]
    fn overflow_discards_speculation_and_accepts_the_next_batch() {
        let recent = Recent::default();
        let paths = |name: &str| HashMap::from([(name.to_owned(), PathBuf::from(name))]);
        recent.publish(paths("old"), false);
        recent.publish(paths("incomplete"), true);
        assert!(recent.0.lock().unwrap().paths.is_empty());
        recent.publish(paths("new"), false);
        assert!(recent.0.lock().unwrap().paths.contains_key("new"));
        assert_eq!(recent.revision(), 3);
    }
}
