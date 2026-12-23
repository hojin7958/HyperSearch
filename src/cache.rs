//! A bounded, versioned binary cache. Lengths are checked against the actual
//! remaining file bytes before allocation, rather than trusting serde lengths.
use crate::model::{Entry, EntryStore, FolderNode, FolderStore, Index, NAME_BLOCK_BYTES, Record};
use rayon::prelude::*;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAGIC: &[u8; 8] = b"QFIDX\0\0\0";
const VERSION: u32 = 3;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000_000;
const MAX_FOLDERS: usize = 2_000_000;
const MAX_ROOTS: usize = 256;
const MAX_PATH_BYTES: usize = 128 * 1024;
const MAX_NAME_BYTES: usize = 32 * 1024;

pub fn load(path: &Path, roots: &[PathBuf]) -> Result<Index, String> {
    let file = File::open(path).map_err(|e| format!("인덱스 열기 실패: {e}"))?;
    let len = file.metadata().map_err(err)?.len();
    if !(48..=MAX_BYTES).contains(&len) {
        return Err("인덱스 파일 크기가 올바르지 않습니다".into());
    }
    let mut input = Input {
        reader: BufReader::new(file),
        remaining: len,
    };
    if input.bytes::<8>()? != *MAGIC {
        return Err("지원하지 않는 인덱스 형식입니다".into());
    }
    let version = input.u32()?;
    if !(1..=VERSION).contains(&version) {
        return Err("지원하지 않는 인덱스 형식입니다".into());
    }
    let scan_ms = input.u64()?;
    let skipped = input.u64()?;
    let built_at = input.i64()?;
    let cached_roots = input.strings(MAX_ROOTS, MAX_PATH_BYTES)?;
    let expected: Vec<String> = roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    if normalized_roots(&cached_roots) != normalized_roots(&expected) {
        return Err("검색 범위가 변경되어 인덱스를 다시 만듭니다".into());
    }
    let excluded_folders = if version >= 3 {
        input.strings(MAX_ROOTS, MAX_PATH_BYTES)?
    } else {
        Vec::new()
    };
    if version >= 2 {
        return load_compact(
            input,
            cached_roots,
            excluded_folders,
            scan_ms,
            skipped,
            built_at,
        );
    }
    // Version 1 migration is streamed directly into the compact stores. Never
    // materialize millions of String/Option-rich legacy records at once.
    let folder_count = input.count(MAX_FOLDERS, 4)?;
    let mut folders = FolderStore::default();
    for _ in 0..folder_count {
        let folder = input.string(MAX_PATH_BYTES)?;
        if folder.is_empty() {
            return Err("인덱스에 빈 경로가 있습니다".into());
        }
        folders.push(folder);
    }
    let count = input.count(MAX_ENTRIES, 9)?;
    let mut entries = EntryStore::default();
    entries.records.try_reserve_exact(count).map_err(err)?;
    for _ in 0..count {
        let name = input.string(MAX_NAME_BYTES)?;
        if name.is_empty() {
            return Err("빈 파일명이 포함된 인덱스입니다".into());
        }
        let parent = input.u32()?;
        if parent as usize >= folders.len() {
            return Err("인덱스의 상위 폴더가 올바르지 않습니다".into());
        }
        let flags = input.bytes::<1>()?[0];
        if flags & !15 != 0 {
            return Err("인덱스 항목 형식이 올바르지 않습니다".into());
        }
        let size = if flags & 1 != 0 {
            Some(input.u64()?)
        } else {
            None
        };
        let created = if flags & 2 != 0 {
            Some(input.i64()?)
        } else {
            None
        };
        let modified = if flags & 4 != 0 {
            Some(input.i64()?)
        } else {
            None
        };
        entries.push(Entry {
            name,
            parent,
            size,
            created,
            modified,
            is_dir: flags & 8 != 0,
        });
    }
    if input.remaining != 0 {
        return Err("인덱스 파일에 예상하지 못한 데이터가 있습니다".into());
    }
    let mut index = Index {
        entries,
        folders,
        roots: cached_roots,
        excluded_folders,
        scan_ms,
        skipped,
        built_at,
    };
    index.compact();
    Ok(index)
}

/// Reuse a cached scope only when it cannot omit a newly included folder.
/// Adding exclusions can filter an old snapshot immediately; removing one
/// requires a fresh sync, even when automatic startup sync is disabled.
/// Commit a narrowed scope so a later removal cannot reuse stale hidden rows.
pub fn load_with_exclusions(
    path: &Path,
    roots: &[PathBuf],
    excluded: &[PathBuf],
) -> Result<Index, String> {
    let mut index = load(path, roots)?;
    let rules = crate::exclusions::FolderExclusions::new(excluded);
    let previous = crate::exclusions::FolderExclusions::from_strings(&index.excluded_folders);
    if !rules.covers(&previous) {
        return Err("제외 폴더 설정이 변경되어 인덱스를 다시 동기화합니다.".into());
    }
    if rules.paths() != previous.paths() {
        rules.apply(&mut index);
        index.compact();
        save(path, &index)?;
    }
    Ok(index)
}

fn load_compact(
    mut input: Input,
    roots: Vec<String>,
    excluded_folders: Vec<String>,
    scan_ms: u64,
    skipped: u64,
    built_at: i64,
) -> Result<Index, String> {
    let folder_count = input.u32()? as usize;
    let node_count = input.u32()? as usize;
    let folder_bytes = input.u32()? as usize;
    let count = input.u32()? as usize;
    let name_bytes = input.u32()? as usize;
    let wide_count = input.u32()? as usize;
    let needed = folder_count as u64 * 4
        + node_count as u64 * 12
        + folder_bytes as u64
        + count as u64 * 28
        + name_bytes as u64
        + wide_count as u64 * 12;
    if folder_count > MAX_FOLDERS
        || node_count > MAX_ENTRIES
        || count > MAX_ENTRIES
        || wide_count > count.saturating_mul(2)
        || needed != input.remaining
    {
        return Err("압축 인덱스 길이가 올바르지 않습니다".into());
    }
    let mut folders = FolderStore::default();
    folders.ids = input
        .words::<1>(folder_count)?
        .into_iter()
        .map(|[id]| id)
        .collect();
    folders.nodes = input
        .words::<3>(node_count)?
        .into_iter()
        .map(|[parent, offset, len]| FolderNode {
            parent,
            offset,
            len,
        })
        .collect();
    folders.names = input.buffer(folder_bytes)?;
    let mut entries = EntryStore::default();
    // Decode the old seven-word wire records in bounded blocks. Keeping the
    // full wire table alongside the compact table adds ~75 MiB at 2.8M rows.
    entries.records.try_reserve_exact(count).map_err(err)?;
    const RECORDS_PER_BLOCK: usize = 32 * 1024;
    let mut block = vec![[0u32; 7]; RECORDS_PER_BLOCK.min(count)];
    while entries.records.len() < count {
        let len = (count - entries.records.len()).min(block.len());
        let words = &mut block[..len];
        // u32 arrays have no padding, and any initialized bytes form valid words.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), std::mem::size_of_val(words))
        };
        input.read_buffer(bytes)?;
        entries.records.extend(
            words
                .iter()
                .map(|row| Record::from_disk(row.map(u32::from_le))),
        );
    }
    drop(block);
    entries.names = input.buffer(name_bytes)?;
    entries
        .wide_times
        .try_reserve_exact(wide_count)
        .map_err(err)?;
    for _ in 0..wide_count {
        entries.wide_times.push((input.u32()?, input.i64()?));
    }
    let index = Index {
        entries,
        folders,
        roots,
        excluded_folders,
        scan_ms,
        skipped,
        built_at,
    };
    validate(&index)?;
    Ok(index)
}

pub fn save(path: &Path, index: &Index) -> Result<(), String> {
    if index.is_shared() {
        let mut flat = index.materialized();
        if compact_bytes(&flat) > MAX_BYTES {
            // Older dictionaries may contain multiple offsets for identical
            // text. Re-intern the live values before applying the size limit.
            flat.entries = index.entries.iter().map(|entry| entry.to_owned()).collect();
            flat.folders = index.folders.iter().collect();
        }
        return save(path, &flat);
    }
    validate(index)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(err)?;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = path.with_extension(format!("tmp.{}.{nonce}", std::process::id()));
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(err)?;
        let mut output = BufWriter::with_capacity(256 * 1024, file);
        output.write_all(MAGIC).map_err(err)?;
        output.write_all(&VERSION.to_le_bytes()).map_err(err)?;
        output
            .write_all(&index.scan_ms.to_le_bytes())
            .map_err(err)?;
        output
            .write_all(&index.skipped.to_le_bytes())
            .map_err(err)?;
        output
            .write_all(&index.built_at.to_le_bytes())
            .map_err(err)?;
        write_strings(&mut output, &index.roots)?;
        write_strings(&mut output, &index.excluded_folders)?;
        let folders = &index.folders;
        let entries = &index.entries;
        for length in [
            folders.ids.len(),
            folders.nodes.len(),
            folders.names.len(),
            entries.records.len(),
            entries.names.len(),
            entries.wide_times.len(),
        ] {
            output
                .write_all(&(length as u32).to_le_bytes())
                .map_err(err)?;
        }
        if cfg!(target_endian = "little") {
            // FolderNode has exactly its three u32 fields in disk order.
            const { assert!(std::mem::size_of::<FolderNode>() == 12) };
            unsafe {
                write_table(&mut output, &folders.ids)?;
                write_table(&mut output, &folders.nodes)?;
            }
        } else {
            for &id in &folders.ids {
                output.write_all(&id.to_le_bytes()).map_err(err)?;
            }
            for n in &folders.nodes {
                for value in [n.parent, n.offset, n.len] {
                    output.write_all(&value.to_le_bytes()).map_err(err)?;
                }
            }
        }
        output.write_all(&folders.names).map_err(err)?;
        // Keep the 0.5.0 wire format while bounding scratch space to 448 KiB.
        let mut block = Vec::with_capacity(16384);
        for rows in entries.records.chunks(16384) {
            block.clear();
            block.extend(rows.iter().map(Record::disk));
            if cfg!(target_endian = "little") {
                // SAFETY: every element is an initialized array of 7 u32s.
                unsafe { write_table(&mut output, &block)? };
            } else {
                for value in block.as_flattened() {
                    output.write_all(&value.to_le_bytes()).map_err(err)?;
                }
            }
        }
        output.write_all(&entries.names).map_err(err)?;
        for &(row, time) in &entries.wide_times {
            output.write_all(&row.to_le_bytes()).map_err(err)?;
            output.write_all(&time.to_le_bytes()).map_err(err)?;
        }
        output.flush().map_err(err)?;
        output.get_ref().sync_all().map_err(err)?;
        if output.get_ref().metadata().map_err(err)?.len() > MAX_BYTES {
            return Err("인덱스가 캐시 최대 크기를 초과했습니다".into());
        }
        drop(output);
        // On Windows Rust's rename replaces an existing destination file.
        // The old cache remains intact until the complete temp file is synced.
        fs::rename(&temp, path).map_err(err)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn invalid_record() -> String {
    "인덱스 경로 또는 항목이 올바르지 않습니다".to_owned()
}

fn validate(index: &Index) -> Result<(), String> {
    if index.entries.len() > MAX_ENTRIES
        || index.folders.len() > MAX_FOLDERS
        || index.roots.len() > MAX_ROOTS
        || index.excluded_folders.len() > MAX_ROOTS
    {
        return Err("인덱스 항목 수가 최대 범위를 초과했습니다".into());
    }
    let invalid = invalid_record;
    if index
        .roots
        .iter()
        .chain(index.excluded_folders.iter())
        .any(|s| s.is_empty() || s.len() > MAX_PATH_BYTES || s.contains('\0'))
    {
        return Err(invalid());
    }
    let folders = &index.folders;
    let entries = &index.entries;
    if entries.len() >= 65_536 {
        let (folder_result, entry_result) = rayon::join(
            || validate_folders(folders),
            || validate_entries(entries, folders.len()),
        );
        folder_result?;
        entry_result?;
    } else {
        validate_folders(folders)?;
        validate_entries(entries, folders.len())?;
    }
    if compact_bytes(index) > MAX_BYTES {
        return Err("인덱스가 캐시 최대 크기를 초과했습니다".into());
    }
    Ok(())
}

fn compact_bytes(index: &Index) -> u64 {
    let folders = &index.folders;
    let entries = &index.entries;
    68 + folders.ids.len() as u64 * 4
        + folders.nodes.len() as u64 * 12
        + folders.names.len() as u64
        + entries.len() as u64 * 28
        + entries.names.len() as u64
        + entries.wide_times.len() as u64 * 12
        + index
            .roots
            .iter()
            .chain(index.excluded_folders.iter())
            .map(|r| 4 + r.len() as u64)
            .sum::<u64>()
}

fn validate_folders(folders: &FolderStore) -> Result<(), String> {
    let invalid = invalid_record;
    let folder_text = std::str::from_utf8(&folders.names).map_err(err)?;
    let pool_has_nul = memchr::memchr(0, &folders.names).is_some();
    let mut path_lengths = Vec::<u32>::with_capacity(folders.nodes.len());
    for (id, n) in folders.nodes.iter().enumerate() {
        let start = n.offset as usize;
        let end = start.checked_add(n.len as usize).ok_or_else(invalid)?;
        if (n.parent != u32::MAX && n.parent as usize >= id)
            || n.len == 0
            || end > folders.names.len()
            || !folder_text.is_char_boundary(start)
            || !folder_text.is_char_boundary(end)
            || (pool_has_nul && folder_text[start..end].contains('\0'))
        {
            return Err(invalid());
        }
        let parent_length = if n.parent == u32::MAX {
            0
        } else {
            path_lengths[n.parent as usize]
        };
        let length = parent_length.checked_add(n.len).ok_or_else(invalid)?;
        if length as usize > MAX_PATH_BYTES {
            return Err(invalid());
        }
        path_lengths.push(length);
    }
    drop(path_lengths);
    if folders
        .ids
        .iter()
        .any(|&id| id as usize >= folders.nodes.len())
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_entries(entries: &EntryStore, folder_count: usize) -> Result<(), String> {
    let invalid = invalid_record;
    // Mark each validated name prefix. Records can reuse a name many times;
    // a bit lookup checks its exact boundary without decoding its text again.
    let mut name_starts = vec![[0u64; 2]; entries.names.len().div_ceil(64)];
    // Row offsets are untrusted hints. Pick word-aligned ones to divide the
    // bitmap without overlap. Each slice must parse exactly from its first
    // byte through its end, proving every split is a real filename boundary.
    let mut anchors = Vec::new();
    if entries.len() >= 65_536 && entries.names.len() >= 512 * 1024 {
        let stride = (entries.records.len() / 65_536).max(1);
        anchors.extend(entries.records.iter().step_by(stride).filter_map(|record| {
            let start = record.0[0] as usize;
            (start % 64 == 0 && start < entries.names.len()).then_some(start)
        }));
        anchors.sort_unstable();
    }
    let mut start = 0;
    let mut chunks = Vec::new();
    let mut bits = &mut name_starts[..];
    for end in anchors
        .into_iter()
        .chain(std::iter::once(entries.names.len()))
    {
        if end == start || (end != entries.names.len() && end - start < 256 * 1024) {
            continue;
        }
        let (local, rest) = bits.split_at_mut((end - start).div_ceil(64));
        chunks.push((start, &entries.names[start..end], local));
        bits = rest;
        start = end;
    }
    let parts = if chunks.len() > 1 {
        chunks
            .into_par_iter()
            .map(validate_name_block)
            .collect::<Result<Vec<_>, _>>()?
    } else {
        chunks
            .into_iter()
            .map(validate_name_block)
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut boundaries = vec![0];
    let mut names_have_separators = false;
    for (ends, separators) in parts {
        boundaries.extend(ends);
        names_have_separators |= separators;
    }
    let mut last = None;
    for &(key, _) in &entries.wide_times {
        if key as usize >= entries.len() * 2 || last.is_some_and(|old| old >= key) {
            return Err(invalid());
        }
        last = Some(key);
    }
    let valid_row = |(row, record): (usize, &Record)| {
        let r = record.0;
        let start = r[0] as usize;
        if start >= entries.names.len()
            || name_starts[start / 64][0] & (1 << (start % 64)) == 0
            || record.parent() as usize >= folder_count
        {
            return false;
        }
        for (kind, time) in [(0, r[4]), (1, r[5])] {
            if time == u32::MAX - 1
                && entries
                    .wide_times
                    .binary_search_by_key(&(row as u32 * 2 + kind), |&(k, _)| k)
                    .is_err()
            {
                return false;
            }
        }
        true
    };
    if entries.len() >= 65_536 {
        // Keep the optional filename-only accelerator under 2 MiB, even on
        // volumes where almost every filename is Korean. Validation always
        // checks the real prefix bit independently of the Hangul hint.
        use std::sync::atomic::{AtomicUsize, Ordering};
        const LIMIT: usize = 2 * 1024 * 1024 / size_of::<u32>();
        const CHUNK: usize = 32768;
        let count = AtomicUsize::new(0);
        let build = entries.korean_rows.get().is_none();
        let parts = entries
            .records
            .par_chunks(CHUNK)
            .enumerate()
            .map(|(n, chunk)| {
                let mut found = Vec::new();
                let mut collecting = build && count.load(Ordering::Relaxed) < LIMIT;
                for (j, r) in chunk.iter().enumerate() {
                    let row = n * CHUNK + j;
                    if !valid_row((row, r)) {
                        return Err(invalid());
                    }
                    let start = r.0[0] as usize;
                    if collecting && name_starts[start / 64][1] & (1u64 << (start % 64)) != 0 {
                        if count.fetch_add(1, Ordering::Relaxed) < LIMIT {
                            found.push(row as u32)
                        } else {
                            collecting = false;
                        }
                    }
                }
                Ok(found)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let length = count.into_inner();
        if build && length < LIMIT {
            let mut rows = Vec::with_capacity(length);
            for part in parts {
                rows.extend_from_slice(&part);
            }
            let _ = entries.korean_rows.set(rows.into_boxed_slice());
        }
    } else if !entries.records.iter().enumerate().all(valid_row) {
        return Err(invalid());
    }
    // Reuse the validated partitions on the first search of this snapshot.
    let _ = entries.name_blocks.set(boundaries);
    let _ = entries.names_have_separators.set(names_have_separators);
    Ok(())
}

fn validate_name_block(
    (start, bytes, starts): (usize, &[u8], &mut [[u64; 2]]),
) -> Result<(Vec<usize>, bool), String> {
    let mut ends = Vec::new();
    let mut pos = 0;
    let mut block_start = 0;
    let mut has_separator = false;
    while pos < bytes.len() {
        let tail = &bytes[pos..];
        if tail.len() < 4 {
            return Err(invalid_record());
        }
        let length = u32::from_le_bytes(tail[..4].try_into().unwrap()) as usize;
        if length == 0 || length > MAX_NAME_BYTES || length > tail.len() - 4 {
            return Err(invalid_record());
        }
        let name = &tail[4..4 + length];
        let text = std::str::from_utf8(name).map_err(|_| invalid_record())?;
        if !text.is_ascii() && crate::engine::query::korean(text) {
            starts[pos / 64][1] |= 1u64 << (pos % 64);
        }
        if let Some(first) = memchr::memchr3(0, b'/', b'\\', name) {
            if name[first] == 0 || memchr::memchr(0, &name[first + 1..]).is_some() {
                return Err(invalid_record());
            }
            has_separator = true;
        }
        starts[pos / 64][0] |= 1u64 << (pos % 64);
        pos += 4 + length;
        if pos - block_start >= NAME_BLOCK_BYTES || pos == bytes.len() {
            ends.push(start + pos);
            block_start = pos;
        }
    }
    Ok((ends, has_separator))
}

fn normalized_roots(roots: &[String]) -> Vec<String> {
    let mut roots: Vec<_> = roots
        .iter()
        .map(|r| r.replace('/', "\\").trim_end_matches('\\').to_lowercase())
        .collect();
    roots.sort_unstable();
    roots.dedup();
    roots
}

struct Input {
    reader: BufReader<File>,
    remaining: u64,
}
impl Input {
    /// These disk tables consist entirely of little-endian u32s. Arrays have
    /// no padding and every bit pattern is valid before semantic validation.
    fn words<const N: usize>(&mut self, count: usize) -> Result<Vec<[u32; N]>, String> {
        #[cfg(windows)]
        // Arrays of u32 have no padding and all bit patterns are valid.
        let values = unsafe { self.bulk::<[u32; N]>(count)? };
        #[cfg(not(windows))]
        let values = {
            let mut values = Vec::new();
            values.try_reserve_exact(count).map_err(err)?;
            values.resize(count, [0; N]);
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    values.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(values.as_slice()),
                )
            };
            self.read_buffer(bytes)?;
            values
        };
        #[cfg(target_endian = "big")]
        let values = {
            let mut values = values;
            for value in values.as_flattened_mut() {
                *value = u32::from_le(*value);
            }
            values
        };
        Ok(values)
    }
    /// Fill the final allocation without clearing all its pages before the
    /// kernel writes them again. File::open gives us a synchronous handle.
    /// T must contain no padding and accept every bit pattern.
    #[cfg(windows)]
    unsafe fn bulk<T: Copy>(&mut self, count: usize) -> Result<Vec<T>, String> {
        use std::{io::BufRead, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        let length = count
            .checked_mul(std::mem::size_of::<T>())
            .ok_or_else(invalid_record)?;
        if length as u64 > self.remaining {
            return Err("인덱스 파일이 불완전합니다".into());
        }
        let mut values = Vec::<T>::new();
        values.try_reserve_exact(count).map_err(err)?;
        let target = values.as_mut_ptr().cast::<u8>();
        // Start with the bytes already buffered while reading the header.
        let buffered = self.reader.buffer();
        let mut done = length.min(buffered.len());
        unsafe { std::ptr::copy_nonoverlapping(buffered.as_ptr(), target, done) };
        self.reader.consume(done);
        while done < length {
            let mut read = 0;
            let ok = unsafe {
                ReadFile(
                    self.reader.get_ref().as_raw_handle(),
                    target.add(done),
                    (length - done).min(u32::MAX as usize) as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(err(std::io::Error::last_os_error()));
            }
            if read == 0 {
                return Err("인덱스 파일이 불완전합니다".into());
            }
            done += read as usize;
        }
        // All bytes are initialized; callers use only u8 and u32 arrays, for
        // which every bit pattern is valid. Partial reads never set the length.
        unsafe { values.set_len(count) };
        self.remaining -= length as u64;
        Ok(values)
    }
    fn read_buffer(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        if bytes.len() as u64 > self.remaining {
            return Err("인덱스 파일이 불완전합니다".into());
        }
        self.reader.read_exact(bytes).map_err(err)?;
        self.remaining -= bytes.len() as u64;
        Ok(())
    }
    #[cfg(windows)]
    fn buffer(&mut self, length: usize) -> Result<Vec<u8>, String> {
        // A byte accepts every input bit pattern.
        unsafe { self.bulk::<u8>(length) }
    }
    #[cfg(not(windows))]
    fn buffer(&mut self, length: usize) -> Result<Vec<u8>, String> {
        if length as u64 > self.remaining {
            return Err("인덱스 파일이 불완전합니다".into());
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(err)?;
        bytes.resize(length, 0);
        self.read_buffer(&mut bytes)?;
        Ok(bytes)
    }
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        if self.remaining < N as u64 {
            return Err("인덱스 파일이 불완전합니다".into());
        }
        let mut bytes = [0; N];
        self.reader.read_exact(&mut bytes).map_err(err)?;
        self.remaining -= N as u64;
        Ok(bytes)
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_le_bytes(self.bytes()?))
    }
    fn count(&mut self, max: usize, minimum_bytes: u64) -> Result<usize, String> {
        let count = self.u32()? as usize;
        if count > max || count as u64 > self.remaining / minimum_bytes {
            return Err("인덱스 항목 수가 올바르지 않습니다".into());
        }
        Ok(count)
    }
    fn string(&mut self, max: usize) -> Result<String, String> {
        let len = self.u32()? as usize;
        if len > max || len as u64 > self.remaining {
            return Err("인덱스 문자열 길이가 올바르지 않습니다".into());
        }
        let mut bytes = vec![0; len];
        self.reader.read_exact(&mut bytes).map_err(err)?;
        self.remaining -= len as u64;
        let value = String::from_utf8(bytes).map_err(err)?;
        if value.contains('\0') {
            return Err("인덱스 경로가 올바르지 않습니다".into());
        }
        Ok(value)
    }
    fn strings(&mut self, max: usize, max_bytes: usize) -> Result<Vec<String>, String> {
        let count = self.count(max, 4)?;
        let mut strings = Vec::new();
        strings.try_reserve_exact(count).map_err(err)?;
        for _ in 0..count {
            let value = self.string(max_bytes)?;
            if value.is_empty() {
                return Err("인덱스에 빈 경로가 있습니다".into());
            }
            strings.push(value);
        }
        Ok(strings)
    }
}

fn write_string(output: &mut impl Write, value: &str) -> Result<(), String> {
    output
        .write_all(&(value.len() as u32).to_le_bytes())
        .map_err(err)?;
    output.write_all(value.as_bytes()).map_err(err)
}
/// T's initialized bytes must match the serialized layout without padding.
unsafe fn write_table<T>(output: &mut impl Write, table: &[T]) -> Result<(), String> {
    let bytes = unsafe {
        std::slice::from_raw_parts(table.as_ptr().cast::<u8>(), std::mem::size_of_val(table))
    };
    output.write_all(bytes).map_err(err)
}
fn write_strings(output: &mut impl Write, values: &[String]) -> Result<(), String> {
    output
        .write_all(&(values.len() as u32).to_le_bytes())
        .map_err(err)?;
    for value in values {
        write_string(output, value)?;
    }
    Ok(())
}
fn err(error: impl std::fmt::Display) -> String {
    format!("인덱스 캐시 오류: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_rows_reject_invalid_wire_flags_and_parents() {
        assert_eq!(std::mem::size_of::<Record>(), 24);
        for flags in 0..=3 {
            let wire = [1, 1473, 32, 99, 0, u32::MAX, flags];
            assert_eq!(Record::from_disk(wire).disk(), wire);
        }
        for (parent, flags) in [(0, 4), (0, u32::MAX), (1 << 30, 1), (u32::MAX, 0)] {
            let mut index = fixture();
            index.entries.records[0] = Record::from_disk([0, parent, 0, 0, 0, 0, flags]);
            assert!(validate(&index).is_err());
        }
    }
    #[test]
    fn dense_korean_index_falls_back_without_truncating_matches() {
        use crate::engine::{SearchEngine, SearchOptions};
        let mut index = fixture();
        let count = 2 * 1024 * 1024 / size_of::<u32>() + 1;
        index.entries.wide_times.clear();
        index.entries.records = vec![Record::from_disk([0, 0, 0, 0, 0, 0, 0]); count];
        validate(&index).unwrap();
        assert!(index.entries.korean_rows.get().is_none());
        let engine = SearchEngine::new(std::sync::Arc::new(index));
        let r = engine.search("한글", &SearchOptions::default()).unwrap();
        assert_eq!(r.scanned_rows, count);
        assert_eq!(r.rows.len(), count);
        assert!(r.rows.iter().copied().eq((0..count as u32).rev()));
    }
    #[test]
    fn korean_candidates_follow_patched_and_moved_rows() {
        use crate::engine::{SearchEngine, SearchOptions};
        use std::sync::Arc;
        let mut index = fixture();
        index.entries = (0..100_050)
            .map(|id| Entry {
                name: match id {
                    43 => "discard",
                    100_049 => "보고서 2026.txt",
                    0 => "report kelvin",
                    53 => "report Kelvin",
                    23 => "report only",
                    _ => "other",
                }
                .to_owned(),
                parent: 0,
                size: Some(1),
                created: None,
                modified: None,
                is_dir: false,
            })
            .collect();
        validate(&index).unwrap();
        assert_eq!(index.entries.korean_rows.get().unwrap().as_ref(), [100_049]);
        index.share();
        index.entries.retain(|e| e.name != "discard");
        index.entries.push(Entry {
            name: "보고서 2027.txt".into(),
            parent: 0,
            size: Some(2),
            created: None,
            modified: None,
            is_dir: false,
        });
        let search = SearchEngine::new(Arc::new(index));
        let opts = SearchOptions::default();
        for (q, count) in [
            ("ㅂㄱㅅ", 2),
            ("보고서 2026", 1),
            ("ㅂㄱㅅ 2027", 1),
            ("보고서", 2),
            ("kelvin report", 2),
            ("report kelvin", 2),
            ("report only", 1),
        ] {
            let r = search.search(q, &opts).unwrap();
            assert_eq!(r.rows.len(), count, "{q}");
            if q == "ㅂㄱㅅ" {
                assert_eq!(r.scanned_rows, 2);
            }
        }
    }
    fn fixture() -> Index {
        Index {
            roots: vec!["C:\\자료".into()],
            folders: vec!["C:\\자료".into()].into(),
            entries: vec![Entry {
                name: "한글.txt".into(),
                parent: 0,
                size: Some(42),
                created: Some(-1),
                modified: None,
                is_dir: false,
            }]
            .into_iter()
            .collect(),
            scan_ms: 100,
            skipped: 2,
            built_at: 12345,
            excluded_folders: Vec::new(),
        }
    }
    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!(
            "quickfind-cache-test-{}-{}.bin",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
    #[test]
    fn roundtrip_replace_and_root_validation() {
        let path = temp();
        let index = fixture();
        save(&path, &index).unwrap();
        save(&path, &index).unwrap();
        let loaded = load(&path, &[PathBuf::from("c:\\자료\\")]).unwrap();
        assert_eq!(loaded.entry(0).name, "한글.txt");
        assert_eq!(loaded.entry(0).created, Some(-1));
        assert_eq!(loaded.entry(0).size, Some(42));
        assert_eq!(loaded.skipped, 2);
        assert!(load(&path, &[PathBuf::from("D:\\")]).is_err());
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn name_references_require_a_validated_prefix() {
        let mut index = fixture();
        index.entries.records[0].0[0] = 1;
        assert!(validate(&index).is_err());
        index.entries.records[0].0[0] = u32::MAX;
        assert!(validate(&index).is_err());
        index.entries.records[0].0[0] = 0;
        index.entries.names[4] = 0;
        assert!(validate(&index).is_err());
        index.entries.names[4] = 0xff;
        assert!(validate(&index).is_err());
    }
    #[test]
    fn parallel_validation_checks_late_names_and_rows() {
        let mut index = fixture();
        let entry = index.entry(0).to_owned();
        for row in 0..66_000 {
            index.entries.push(Entry {
                name: format!("파일_{row}.txt"),
                ..entry.clone()
            });
        }
        index.entries.push(Entry {
            name: "part/file".into(),
            ..entry
        });
        validate(&index).unwrap();
        assert_eq!(index.entries.names_have_separators.get(), Some(&true));
        let last = index.entries.names.last_mut().unwrap();
        let original = *last;
        *last = 0; // A separator earlier in this name must not hide the NUL.
        assert!(validate(&index).is_err());
        *index.entries.names.last_mut().unwrap() = 0xff;
        assert!(validate(&index).is_err());
        *index.entries.names.last_mut().unwrap() = original;
        index.entries.records.last_mut().unwrap().0[1] = u32::MAX;
        assert!(validate(&index).is_err());
    }
    #[test]
    fn sampled_record_offset_inside_a_name_cannot_split_the_pool() {
        let mut index = fixture();
        index.entries = EntryStore::default();
        let sample = Entry {
            name: "x".repeat(60),
            parent: 0,
            size: None,
            created: None,
            modified: None,
            is_dir: false,
        };
        for i in 0..65_536 {
            index.entries.push(Entry {
                name: format!("{i:06}{}", sample.name),
                ..sample.clone()
            });
        }
        validate(&index).unwrap();
        // The first 64-byte aligned point after the sampling threshold lands
        // in the middle of a 70-byte record, not on its length prefix.
        index.entries.records[0].0[0] = 256 * 1024;
        assert!(validate(&index).is_err());
    }
    #[test]
    fn bulk_read_rejects_a_short_file_after_the_buffered_prefix() {
        let path = temp();
        fs::write(&path, [19; 48]).unwrap();
        let mut input = Input {
            reader: BufReader::with_capacity(8, File::open(&path).unwrap()),
            remaining: 400,
        };
        assert_eq!(input.bytes::<1>().unwrap(), [19]);
        assert!(input.words::<7>(5).is_err());
        drop(input);
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn rejects_truncated_and_oversized_lengths_without_allocating_them() {
        let path = temp();
        save(&path, &fixture()).unwrap();
        let original = fs::read(&path).unwrap();
        for length in [0, 20, original.len() - 1] {
            fs::write(&path, &original[..length]).unwrap();
            assert!(load(&path, &[PathBuf::from("C:\\자료")]).is_err());
        }
        let mut corrupt = original;
        // roots count follows magic/version and the three eight-byte stats.
        corrupt[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, corrupt).unwrap();
        assert!(load(&path, &[PathBuf::from("C:\\자료")]).is_err());
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn v2_cache_migrates_and_exclusion_removal_requires_sync() {
        let path = temp();
        let index = fixture();
        let roots = [PathBuf::from("C:\\자료")];
        save(&path, &index).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let excluded_offset = 40 + index.roots.iter().map(|root| 4 + root.len()).sum::<usize>();
        bytes.drain(excluded_offset..excluded_offset + 4);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        let loaded = load(&path, &roots).unwrap();
        assert_eq!(loaded.entry(0).name, "한글.txt");
        assert!(loaded.excluded_folders.is_empty());
        let excluded = [PathBuf::from("C:\\자료")];
        let filtered = load_with_exclusions(&path, &roots, &excluded).unwrap();
        assert!(filtered.is_empty());
        save(&path, &filtered).unwrap();
        assert!(
            load_with_exclusions(&path, &roots, &excluded)
                .unwrap()
                .is_empty()
        );
        assert!(load_with_exclusions(&path, &roots, &[]).is_err());
        assert!(load_with_exclusions(&path, &roots, &[PathBuf::from("C:\\자료\\하위")]).is_err());
        assert!(
            load_with_exclusions(&path, &roots, &[PathBuf::from("C:\\")])
                .unwrap()
                .is_empty()
        );
        let mut corrupt = fs::read(&path).unwrap();
        corrupt[excluded_offset..excluded_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, corrupt).unwrap();
        assert!(load(&path, &roots).is_err());
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn migrates_legacy_v1_without_losing_metadata() {
        let path = temp();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&10u64.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&100i64.to_le_bytes());
        write_strings(&mut bytes, &["C:\\資料".into()]).unwrap();
        write_strings(&mut bytes, &["C:\\資料".into()]).unwrap();
        bytes.extend_from_slice(&1u32.to_le_bytes());
        write_string(&mut bytes, "파일.PDF").unwrap();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.push(7);
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        bytes.extend_from_slice(&(-123456i64).to_le_bytes());
        bytes.extend_from_slice(&9_999_999_999i64.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        let index = load(&path, &[PathBuf::from("C:\\資料")]).unwrap();
        assert_eq!(index.entry(0).name, "파일.PDF");
        assert_eq!(index.entry(0).size, Some(u64::MAX));
        assert_eq!(index.entry(0).created, Some(-123456));
        assert_eq!(index.entry(0).modified, Some(9_999_999_999));
        save(&path, &index).unwrap();
        let restored = load(&path, &[PathBuf::from("C:\\資料")]).unwrap();
        assert_eq!(restored.entry(0).created, index.entry(0).created);
        assert_eq!(restored.entry(0).modified, index.entry(0).modified);
        fs::remove_file(path).unwrap();
    }
}
