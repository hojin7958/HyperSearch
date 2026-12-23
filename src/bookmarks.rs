//! User bookmarks are separate from the size-limited service configuration.
use crate::{engine::SearchOptions, platform};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Bookmark {
    pub title: String,
    pub query: String,
    pub options: SearchOptions,
}
fn path() -> PathBuf {
    platform::local_data_dir().join("bookmarks.json")
}
pub(crate) fn load() -> Result<Vec<Bookmark>, String> {
    match fs::read(path()) {
        Ok(data) => serde_json::from_slice(&data)
            .map_err(|_| "즐겨찾기 파일을 읽지 못했습니다. 기존 파일을 보존합니다.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}
pub(crate) fn save(entries: &[Bookmark]) -> Result<(), String> {
    let target = path();
    let directory = target.parent().unwrap();
    fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let tmp = directory.join(format!(
        "bookmarks-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(&serde_json::to_vec_pretty(entries)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("즐겨찾기 저장 실패 · {e}"))
}
pub(crate) fn add(query: &str, options: SearchOptions) -> Result<String, String> {
    let mut entries = load()?;
    if let Some(e) = entries
        .iter()
        .find(|e| e.query == query && e.options == options)
    {
        return Ok(format!("이미 저장된 검색 · {}", e.title));
    }
    let name = if query.trim().is_empty() {
        "전체 목록"
    } else {
        query.trim()
    };
    let mut title = name.to_owned();
    let mut n = 2;
    while entries.iter().any(|e| e.title == title) {
        title = format!("{name} ({n})");
        n += 1;
    }
    entries.push(Bookmark {
        title,
        query: query.into(),
        options,
    });
    save(&entries)?;
    Ok("즐겨찾기에 저장했습니다 · Ctrl+B로 열기".into())
}
