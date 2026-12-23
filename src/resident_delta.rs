//! Small cumulative metadata patches relative to a committed service snapshot.
use crate::model::{Entry, Index};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io::Read, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub entry: Option<Entry>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Delta {
    pub base: u128,
    pub revision: u128,
    pub updated: u64,
    #[serde(default)]
    pub request_id: u128,
    pub changes: Vec<Change>,
}
pub fn read(path: &Path) -> Result<Delta, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(32 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 32 * 1024 * 1024 {
        return Err("변경 목록 크기 한도 초과".into());
    }
    let delta: Delta = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if delta.changes.len() > 65_536 {
        return Err("변경 목록 항목 한도 초과".into());
    }
    Ok(delta)
}
pub fn apply(index: &Index, delta: &Delta) -> Result<Index, String> {
    let mut changed = index.clone();
    apply_changes(&mut changed, &delta.changes)?;
    changed.built_at = delta.updated as i64;
    Ok(changed)
}

// Resolve against the unmodified folder table first. Inserting a folder
// invalidates its lookup, so rebuilding it per newly created parent is quadratic.
pub(crate) fn apply_changes(index: &mut Index, changes: &[Change]) -> Result<(), String> {
    let mut updates = HashMap::<u32, HashMap<String, Option<Entry>>>::new();
    let mut new_ids = HashMap::new();
    let mut parents = Vec::new();
    let roots = crate::exclusions::FolderExclusions::from_strings(&index.roots);
    let excluded = crate::exclusions::FolderExclusions::from_strings(&index.excluded_folders);
    for change in changes {
        let path = Path::new(&change.path);
        let parent = path.parent().ok_or("변경 항목 상위 경로 오류")?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("변경 항목 이름 오류")?;
        if name.contains(['\\', '/', '\0']) || name.is_empty() || !path.is_absolute() {
            return Err("변경 항목 경로 오류".into());
        }
        let parent = match index.folders.find_path(&parent.to_string_lossy()) {
            Some(id) => id,
            None if change.entry.is_none() => continue,
            None => {
                if !roots.matches(parent)
                    || excluded.matches(path)
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err("변경 항목이 검색 범위를 벗어났습니다.".into());
                }
                *new_ids
                    .entry(crate::exclusions::path_key(parent))
                    .or_insert_with(|| {
                        let id = (index.folders.len() + parents.len()) as u32;
                        parents.push(parent.to_string_lossy().into_owned());
                        id
                    })
            }
        };
        let entry = match &change.entry {
            Some(entry) => {
                if entry.name != name {
                    return Err("변경 항목 이름 불일치".into());
                }
                let mut entry = entry.clone();
                entry.parent = parent;
                Some(entry)
            }
            None => None,
        };
        updates
            .entry(parent)
            .or_default()
            .insert(name.to_lowercase(), entry);
    }
    for path in parents {
        index.folders.push(path);
    }
    index
        .entries
        .retain_in_folders(index.folders.len(), &updates, |entry, names| {
            !names.contains_key(&entry.name.to_lowercase())
        });
    for entry in updates
        .into_values()
        .flat_map(HashMap::into_values)
        .flatten()
    {
        index.entries.push(entry);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_nested_parents_are_shared_across_replays_and_scoped_to_roots() {
        let mut index = Index::default();
        index.roots.push(r"C:\work".into());
        index.excluded_folders.push(r"C:\work\private".into());
        index.folders.push(index.roots[0].clone());
        index.share();
        let save = |path: &str| Change {
            path: path.to_string(),
            entry: Some(Entry {
                name: Path::new(path)
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .into(),
                parent: 0,
                size: Some(5),
                created: None,
                modified: None,
                is_dir: false,
            }),
        };
        let mut delta = Delta {
            changes: vec![
                save(r"C:\work\새 폴더\하위\a.txt"),
                save(r"c:\WORK\새 폴더\하위\b.txt"),
            ],
            ..Delta::default()
        };
        let first = apply(&index, &delta).unwrap();
        let repeated = apply(&first, &delta).unwrap();
        assert_eq!(index.folders.len(), 1);
        assert_eq!(repeated.folders.len(), 2);
        assert_eq!(repeated.len(), 2);
        assert_eq!(repeated.entry(0).parent, repeated.entry(1).parent);
        delta.changes[0].entry = None;
        let deleted = apply(&repeated, &delta).unwrap();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted.full_path(0), r"C:\work\새 폴더\하위\b.txt");
        for outside in [r"C:\work2\bad", r"C:\work\..\bad", r"C:\work\private\bad"] {
            delta.changes = vec![save(outside)];
            assert!(apply(&index, &delta).is_err());
        }
    }
    #[test]
    fn cumulative_patches_are_idempotent_and_preserve_previous_snapshot() {
        let mut index = Index::default();
        index.folders.push("C:\\files".into());
        index.entries.push(Entry {
            name: "old.txt".into(),
            parent: 0,
            size: Some(1),
            created: None,
            modified: None,
            is_dir: false,
        });
        index.share();
        let delta = Delta {
            changes: vec![
                Change {
                    path: "C:\\files\\old.txt".into(),
                    entry: None,
                },
                Change {
                    path: "C:\\files\\new.txt".into(),
                    entry: Some(Entry {
                        name: "new.txt".into(),
                        parent: 99,
                        size: Some(2),
                        created: Some(-1),
                        modified: Some(i64::MAX),
                        is_dir: false,
                    }),
                },
            ],
            ..Delta::default()
        };
        let first = apply(&index, &delta).unwrap();
        let second = apply(&first, &delta).unwrap();
        assert_eq!(index.entry(0).name, "old.txt");
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(second.full_path(0), "C:\\files\\new.txt");
        assert_eq!(second.entry(0).modified, Some(i64::MAX));
    }
}
