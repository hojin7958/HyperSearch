//! Bounded diagnostic records. Never log search queries or complete file lists.
use std::{
    io::Write,
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
pub fn record(directory: &Path, event: &str, details: serde_json::Value) {
    static LOCK: Mutex<()> = Mutex::new(());
    let Ok(_guard) = LOCK.lock() else { return };
    let path = directory.join("indexer-events.jsonl");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
        let _ = std::fs::rename(&path, directory.join("indexer-events.previous.jsonl"));
    }
    let line = serde_json::json!({"time": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(), "event":event, "details":details});
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

// Opt-in QA timestamps. No paths, file names or search strings.
pub(crate) fn download_trace(stage: &str, count: usize) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("HYPERFINDER_DOWNLOAD_TRACE").is_some()) {
        let us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        eprintln!("download {us} {stage} {count}");
    }
}
