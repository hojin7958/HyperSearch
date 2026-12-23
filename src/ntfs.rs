//! Read-only NTFS indexing for the elevated helper.
//!
//! File names, parent links, logical lengths and timestamps come from the MFT,
//! in large sequential reads. USN is used only as a change log, never as a file
//! timestamp. We never create/reset a journal or lock/write to a volume.
use crate::{
    indexer::ScanProgress,
    model::{EntryView, Index},
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const FRN_MASK: u64 = (1 << 48) - 1;
const MISSING_TIME: i64 = i64::MIN;
const MISSING_SIZE: u64 = u64::MAX;
const NODE_DIRECTORY: u16 = 1;
const NODE_REPARSE: u16 = 2;

// QFMFT003 stores these integer fields in declaration order, little endian.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct DiskNode {
    frn: u64,
    parent: u64,
    name: u32,
    name_len: u16,
    flags: u16,
    size: u64,
    created: i64,
    modified: i64,
}
const _: () = assert!(std::mem::size_of::<DiskNode>() == 48);

impl DiskNode {
    #[cfg(target_endian = "big")]
    fn swap_bytes(&mut self) {
        self.frn = self.frn.swap_bytes();
        self.parent = self.parent.swap_bytes();
        self.name = self.name.swap_bytes();
        self.name_len = self.name_len.swap_bytes();
        self.flags = self.flags.swap_bytes();
        self.size = self.size.swap_bytes();
        self.created = self.created.swap_bytes();
        self.modified = self.modified.swap_bytes();
    }
}

// Keep the QFMFT003 wire layout unchanged. In memory the normal timestamps
// are UNIX seconds. Rare outliers travel with their node via an exception ID,
// so sorting, hard links and row deletion never invalidate a timestamp.
#[derive(Default, Clone, Copy, Debug)]
struct Node {
    frn: u64,
    parent: u64,
    size: u64,
    name: u32,
    name_len: u16,
    flags: u16,
    created: u32,
    modified: u32,
}
const _: () = assert!(std::mem::size_of::<Node>() == 40);
const WIDE: u32 = 0xfc00_0000;
#[derive(Default)]
struct Times(Vec<i64>);
impl Times {
    fn encode(&mut self, time: i64) -> u32 {
        if time == MISSING_TIME {
            return u32::MAX;
        }
        if (time as u64) < WIDE as u64 {
            return time as u32;
        }
        // 67M exception IDs exceed both the 10M-node format limit and
        // the number of timestamps possible in a 1 GiB sidecar.
        let key = WIDE + self.0.len() as u32;
        self.0.push(time);
        key
    }
    #[inline]
    fn decode(&self, time: u32) -> i64 {
        if time < WIDE {
            time as i64
        } else if time == u32::MAX {
            MISSING_TIME
        } else {
            self.0[(time - WIDE) as usize]
        }
    }
    fn optional(&self, time: u32) -> Option<i64> {
        (time != u32::MAX).then(|| self.decode(time))
    }
}

#[derive(Default)]
struct Snapshot {
    times: Times,
    drive: u8,
    serial: u64,
    journal_id: u64,
    next_usn: i64,
    nodes: Vec<Node>,
    names: Vec<u8>,
    skipped: u64,
}
impl Snapshot {
    fn name(&self, node: &Node) -> &str {
        std::str::from_utf8(
            &self.names[node.name as usize..node.name as usize + node.name_len as usize],
        )
        .unwrap()
    }
    fn add(&mut self, parsed: &Parsed) -> Result<(), String> {
        for name in &parsed.names {
            if name.namespace == 2
                || (name.name == "." && parsed.frn & FRN_MASK != 5)
                || name.name.is_empty()
            {
                continue;
            }
            let offset = u32::try_from(self.names.len())
                .map_err(|_| "NTFS 파일명 풀이 지원 한도를 초과했습니다.")?;
            let len = u16::try_from(name.name.len()).map_err(|_| "NTFS 파일명이 너무 깁니다.")?;
            self.names.extend_from_slice(name.name.as_bytes());
            self.nodes.push(Node {
                frn: parsed.frn,
                parent: name.parent,
                name: offset,
                name_len: len,
                flags: (if parsed.is_dir { NODE_DIRECTORY } else { 0 })
                    | (if parsed.is_reparse { NODE_REPARSE } else { 0 }),
                size: parsed.size.unwrap_or(MISSING_SIZE),
                created: self.times.encode(parsed.created.unwrap_or(MISSING_TIME)),
                modified: self.times.encode(parsed.modified.unwrap_or(MISSING_TIME)),
            });
        }
        Ok(())
    }
}

#[derive(Default, Debug, Clone)]
struct Parsed {
    frn: u64,
    base: u64,
    is_dir: bool,
    is_reparse: bool,
    created: Option<i64>,
    modified: Option<i64>,
    size: Option<u64>,
    names: Vec<FileName>,
}
#[derive(Debug, Clone)]
struct FileName {
    parent: u64,
    namespace: u8,
    name: String,
}
#[derive(Clone, Copy, Debug)]
struct Run {
    vcn: u64,
    lcn: u64,
    clusters: u64,
}

/// Preserve base metadata even when all its names live in extension records.
/// Resolve all DATA attributes before adding extension names, so their result
/// cannot depend on the order in which extension segments happen to appear.
fn merge_extensions(
    snapshot: &mut Snapshot,
    mut nameless_bases: std::collections::HashMap<u64, Parsed>,
    extensions: Vec<Parsed>,
) -> Result<(), String> {
    use std::collections::HashSet;
    for extension in &extensions {
        if let Some(size) = extension.size {
            let found = snapshot
                .nodes
                .partition_point(|n| (n.frn & FRN_MASK) < (extension.base & FRN_MASK));
            let mut cursor = found;
            while let Some(node) = snapshot
                .nodes
                .get_mut(cursor)
                .filter(|n| n.frn == extension.base)
            {
                node.size = size;
                cursor += 1;
            }
            if let Some(base) = nameless_bases.get_mut(&extension.base) {
                base.size = Some(size);
            }
        }
    }
    let mut additions = Vec::new();
    let mut has_long_names = HashSet::new();
    for mut extension in extensions {
        let base = extension.base;
        let found = snapshot
            .nodes
            .partition_point(|n| (n.frn & FRN_MASK) < (base & FRN_MASK));
        if let Some(meta) = snapshot.nodes.get(found).filter(|n| n.frn == base) {
            extension.is_dir = meta.flags & NODE_DIRECTORY != 0;
            extension.is_reparse = meta.flags & NODE_REPARSE != 0;
            extension.created = snapshot.times.optional(meta.created);
            extension.modified = snapshot.times.optional(meta.modified);
            extension.size = (meta.size != MISSING_SIZE).then_some(meta.size);
        } else if let Some(meta) = nameless_bases.get(&base) {
            extension.is_dir = meta.is_dir;
            extension.is_reparse = meta.is_reparse;
            extension.created = meta.created;
            extension.modified = meta.modified;
            extension.size = meta.size;
        } else {
            continue;
        }
        extension.frn = base;
        extension.base = 0;
        if extension.names.iter().any(|name| name.namespace != 2) {
            has_long_names.insert(base);
        }
        additions.push(extension);
    }
    let old_len = snapshot.nodes.len();
    for extension in additions {
        snapshot.add(&extension)?;
    }
    // A DOS-only base is a valid searchable entry if there is no long-name
    // extension. Do not expose its alias when a long name was found.
    for (frn, mut base) in nameless_bases.drain() {
        if !has_long_names.contains(&frn) && !base.names.is_empty() {
            for name in &mut base.names {
                if name.namespace == 2 {
                    name.namespace = 3;
                }
            }
            snapshot.add(&base)?;
        }
    }
    // Base records arrive in MFT order. Sort only the extension names.
    let mut extra = snapshot.nodes.split_off(old_len);
    extra.sort_by_key(|n| n.frn & FRN_MASK);
    merge_tail(&mut snapshot.nodes, extra);
    Ok(())
}

// Probe from the current merge cursor, not the end of the full snapshot.
// Disjoint runs of length r cost O(1 + log(r + 1)) comparisons. The combined
// work after sorting the edits stays linear, including dense replacements.
fn matching_run(len: usize, matches: impl Fn(usize) -> bool) -> usize {
    let mut lo = 0;
    let mut hi = 1;
    while hi <= len && matches(hi - 1) {
        lo = hi;
        hi *= 2;
    }
    hi = hi.min(len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if matches(mid) { lo = mid + 1 } else { hi = mid }
    }
    lo
}

/// Append a sorted group by shifting each original run at most once. Keep
/// base names first when merging another name for an existing hard link.
fn merge_tail(nodes: &mut Vec<Node>, extra: Vec<Node>) {
    if extra.is_empty() {
        return;
    }
    let mut end = nodes.len();
    let mut out = end + extra.len();
    nodes.resize(out, Node::default());
    for node in extra.into_iter().rev() {
        let pos = end
            - matching_run(end, |i| {
                (nodes[end - 1 - i].frn & FRN_MASK) > (node.frn & FRN_MASK)
            });
        let dest = out - (end - pos);
        nodes.copy_within(pos..end, dest);
        nodes[dest - 1] = node;
        out = dest - 1;
        end = pos;
    }
}

fn affected_parent_references(
    snapshot: &Snapshot,
    affected_numbers: &std::collections::HashSet<u64>,
    refreshed: &[Parsed],
) -> std::collections::HashSet<u64> {
    let mut parents = std::collections::HashSet::new();
    for node in &snapshot.nodes {
        if affected_numbers.contains(&(node.frn & FRN_MASK)) {
            parents.insert(node.parent);
        }
    }
    for parsed in refreshed {
        for name in &parsed.names {
            parents.insert(name.parent);
        }
    }
    parents
}

fn u16_at(b: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(p..p + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(p..p + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], p: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(p..p + 8)?.try_into().ok()?))
}
fn i64_at(b: &[u8], p: usize) -> Option<i64> {
    Some(i64::from_le_bytes(b.get(p..p + 8)?.try_into().ok()?))
}
fn filetime(ticks: u64) -> Option<i64> {
    (ticks != 0).then_some((ticks / 10_000_000) as i64 - 11_644_473_600)
}

/// Restore and validate every 512-byte update-sequence trailer before parsing.
/// A torn/concurrently-written record is retried through the filesystem IOCTL.
fn fixup(record: &mut [u8]) -> Result<(), String> {
    if record.get(..4) != Some(b"FILE") {
        return Err("NTFS FILE 서명이 없습니다.".into());
    }
    let start = u16_at(record, 4).ok_or("잘린 NTFS 헤더")? as usize;
    let count = u16_at(record, 6).ok_or("잘린 NTFS 헤더")? as usize;
    if count != record.len() / 512 + 1 || start < 8 || start + count * 2 > 510 {
        return Err("NTFS 업데이트 시퀀스 범위가 올바르지 않습니다.".into());
    }
    let sequence = u16_at(record, start).ok_or("잘린 NTFS 시퀀스")?;
    for sector in 1..count {
        let end = sector * 512 - 2;
        if u16_at(record, end) != Some(sequence) {
            return Err("동시에 변경된 NTFS 레코드입니다.".into());
        }
    }
    for sector in 1..count {
        let end = sector * 512 - 2;
        let word = u16_at(record, start + sector * 2).unwrap().to_le_bytes();
        record[end..end + 2].copy_from_slice(&word);
    }
    Ok(())
}

/// FSCTL_GET_NTFS_FILE_RECORD supplies the filesystem's logical record, whose
/// cached contents can be newer than its saved on-disk USA trailer words. Only
/// apply disk fixups when *all* trailers carry the tag; otherwise validate the
/// actual logical header/attributes rather than comparing stale saved words.
fn normalize_ioctl_record(record: &mut [u8]) -> Result<(), String> {
    if record.get(..4) != Some(b"FILE") {
        return Err("NTFS FILE 서명이 없습니다.".into());
    }
    let start = u16_at(record, 4).ok_or("잘린 NTFS 헤더")? as usize;
    let count = u16_at(record, 6).ok_or("잘린 NTFS 헤더")? as usize;
    if record.len() < 512
        || record.len() % 512 != 0
        || count != record.len() / 512 + 1
        || start < 8
        || start + count * 2 > 510
    {
        return Err("NTFS 업데이트 시퀀스 범위가 올바르지 않습니다.".into());
    }
    let tag = u16_at(record, start).unwrap();
    if (1..count).all(|sector| u16_at(record, sector * 512 - 2) == Some(tag)) {
        fixup(record)?;
    }
    let allocated = u32_at(record, 28).ok_or("잘린 NTFS 파일 크기")? as usize;
    if allocated != record.len() {
        return Err("NTFS 파일 레코드 할당 크기가 올바르지 않습니다.".into());
    }
    let first = u16_at(record, 20).ok_or("잘린 NTFS 속성 헤더")? as usize;
    if first < start + count * 2 || first % 8 != 0 {
        return Err("NTFS 속성 시작 범위가 올바르지 않습니다.".into());
    }
    for attribute in attributes(record)? {
        let minimum = match attribute[8] {
            0 => 24,
            1 => 64,
            _ => return Err("NTFS 속성 형식이 올바르지 않습니다.".into()),
        };
        if attribute.len() < minimum {
            return Err("잘린 NTFS 속성 헤더입니다.".into());
        }
        let name_len = attribute[9] as usize * 2;
        let name_start = u16_at(attribute, 10).unwrap() as usize;
        if name_len > 0 && (name_start < minimum || name_start + name_len > attribute.len()) {
            return Err("NTFS 속성 이름 범위가 올바르지 않습니다.".into());
        }
        if attribute[8] == 0 {
            let value_len = u32_at(attribute, 16).unwrap() as usize;
            let value_start = u16_at(attribute, 20).unwrap() as usize;
            if value_start < minimum
                || value_start
                    .checked_add(value_len)
                    .is_none_or(|end| end > attribute.len())
            {
                return Err("NTFS 상주 속성 범위가 올바르지 않습니다.".into());
            }
        } else {
            let run_start = u16_at(attribute, 32).unwrap() as usize;
            if run_start < minimum || run_start >= attribute.len() {
                return Err("NTFS 비상주 속성 범위가 올바르지 않습니다.".into());
            }
        }
    }
    Ok(())
}

fn attributes(record: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut position = u16_at(record, 20).ok_or("잘린 NTFS 속성 헤더")? as usize;
    let used = u32_at(record, 24).ok_or("잘린 NTFS 크기")? as usize;
    if position < 42 || used > record.len() || position > used {
        return Err("NTFS 속성 범위 오류".into());
    }
    let mut found = Vec::new();
    while position + 4 <= used {
        if u32_at(record, position) == Some(u32::MAX) {
            return Ok(found);
        }
        let len = u32_at(record, position + 4).ok_or("잘린 NTFS 속성")? as usize;
        if len < 24 || len % 8 != 0 || len > used - position {
            return Err("NTFS 속성 길이 오류".into());
        }
        found.push(&record[position..position + len]);
        position += len;
    }
    Err("NTFS 속성 종료 표시가 없습니다.".into())
}
fn resident(attribute: &[u8]) -> Option<&[u8]> {
    if *attribute.get(8)? != 0 {
        return None;
    }
    let size = u32_at(attribute, 16)? as usize;
    let start = u16_at(attribute, 20)? as usize;
    if start < 24 {
        return None;
    }
    attribute.get(start..start.checked_add(size)?)
}

fn parse_record(record: &[u8], number: u64) -> Result<Option<Parsed>, String> {
    let flags = u16_at(record, 22).ok_or("잘린 NTFS 파일 헤더")?;
    if flags & 1 == 0 {
        return Ok(None);
    }
    let sequence = u16_at(record, 16).ok_or("잘린 NTFS 순서번호")?;
    let mut out = Parsed {
        frn: number | (u64::from(sequence) << 48),
        base: u64_at(record, 32).ok_or("잘린 NTFS 기본 레코드")?,
        is_dir: flags & 2 != 0,
        ..Parsed::default()
    };
    for attribute in attributes(record)? {
        match u32_at(attribute, 0).unwrap() {
            0x10 => {
                if let Some(value) = resident(attribute).filter(|v| v.len() >= 36) {
                    out.created = filetime(u64_at(value, 0).unwrap());
                    out.modified = filetime(u64_at(value, 8).unwrap());
                    out.is_reparse = u32_at(value, 32).unwrap() & 0x400 != 0;
                }
            }
            0x30 => {
                if let Some(value) = resident(attribute).filter(|v| v.len() >= 66) {
                    let chars = value[64] as usize;
                    let bytes = value.get(66..66 + chars * 2).ok_or("잘린 NTFS 파일명")?;
                    let wide: Vec<u16> = bytes
                        .chunks_exact(2)
                        .map(|p| u16::from_le_bytes([p[0], p[1]]))
                        .collect();
                    let name = String::from_utf16_lossy(&wide);
                    if name.contains(['\\', '/', '\0']) {
                        return Err("NTFS 파일명에 경로 구분자가 있습니다.".into());
                    }
                    out.names.push(FileName {
                        parent: u64_at(value, 0).unwrap(),
                        namespace: value[65],
                        name,
                    });
                }
            }
            0x80 if attribute[9] == 0 => {
                if attribute[8] == 0 {
                    out.size = resident(attribute).map(|v| v.len() as u64);
                } else if u64_at(attribute, 16) == Some(0) {
                    out.size = u64_at(attribute, 48);
                }
            }
            _ => {}
        }
    }
    // A genuinely empty file has a resident zero-length unnamed $DATA. If its
    // $DATA lives in an extension, metadata is merged after the sequential pass.
    Ok(Some(out))
}

fn parse_runs(attribute: &[u8]) -> Result<Vec<Run>, String> {
    if attribute.get(8) != Some(&1) {
        return Err("NTFS 비상주 데이터 속성이 아닙니다.".into());
    }
    let mut vcn = u64_at(attribute, 16).ok_or("잘린 NTFS VCN")?;
    let mut pos = u16_at(attribute, 32).ok_or("잘린 NTFS 런 목록")? as usize;
    let mut lcn = 0_i64;
    let mut runs = Vec::new();
    loop {
        let head = *attribute.get(pos).ok_or("잘린 NTFS 런 목록")?;
        pos += 1;
        if head == 0 {
            break;
        }
        let count_bytes = (head & 15) as usize;
        let offset_bytes = (head >> 4) as usize;
        if count_bytes == 0
            || count_bytes > 8
            || offset_bytes == 0
            || offset_bytes > 8
            || pos + count_bytes + offset_bytes > attribute.len()
        {
            return Err("지원하지 않는 NTFS 희소/손상 런 목록입니다.".into());
        }
        let mut n = [0_u8; 8];
        n[..count_bytes].copy_from_slice(&attribute[pos..pos + count_bytes]);
        let clusters = u64::from_le_bytes(n);
        pos += count_bytes;
        let sign = attribute[pos + offset_bytes - 1] & 0x80 != 0;
        let mut delta = if sign { [0xff; 8] } else { [0; 8] };
        delta[..offset_bytes].copy_from_slice(&attribute[pos..pos + offset_bytes]);
        pos += offset_bytes;
        lcn = lcn
            .checked_add(i64::from_le_bytes(delta))
            .ok_or("NTFS LCN 오버플로")?;
        if lcn < 0 || clusters == 0 {
            return Err("올바르지 않은 NTFS 런입니다.".into());
        }
        runs.push(Run {
            vcn,
            lcn: lcn as u64,
            clusters,
        });
        vcn = vcn.checked_add(clusters).ok_or("NTFS VCN 오버플로")?;
    }
    Ok(runs)
}

#[derive(serde::Serialize)]
pub struct FastReport {
    pub entries: usize,
    pub elapsed_ms: u64,
    pub replayed_volumes: usize,
    pub rebuilt_volumes: usize,
    pub changed_records: usize,
    pub hydrated_records: usize,
    pub source: &'static str,
    pub timings: FastTimings,
}
#[derive(Default, serde::Serialize)]
pub struct FastTimings {
    pub load_ms: f64,
    pub replay_ms: f64,
    pub hydrate_ms: f64,
    pub build_ms: f64,
    pub sidecar_save_ms: f64,
    pub cache_save_ms: f64,
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        collections::{HashMap, HashSet},
        ffi::OsStr,
        mem::{size_of, zeroed},
        os::windows::ffi::OsStrExt,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CreateFileW, FILE_BEGIN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING, ReadFile, SetFilePointerEx,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{
                FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_QUERY_USN_JOURNAL,
                FSCTL_READ_USN_JOURNAL, NTFS_VOLUME_DATA_BUFFER, READ_USN_JOURNAL_DATA_V0,
            },
        },
    };

    struct Volume {
        handle: HANDLE,
        data: NTFS_VOLUME_DATA_BUFFER,
        drive: u8,
    }
    impl Drop for Volume {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
    fn os_error(context: &str) -> String {
        format!(
            "{context}: {}",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
        )
    }
    impl Volume {
        fn open(drive: u8) -> Result<Self, String> {
            let device = format!(r"\\.\{}:", drive as char);
            let wide: Vec<u16> = OsStr::new(&device).encode_wide().chain(Some(0)).collect();
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(os_error("NTFS 볼륨 열기 실패 (관리자 권한 필요)"));
            }
            let mut data: NTFS_VOLUME_DATA_BUFFER = unsafe { zeroed() };
            let mut returned = 0;
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_GET_NTFS_VOLUME_DATA,
                    null(),
                    0,
                    (&mut data as *mut NTFS_VOLUME_DATA_BUFFER).cast(),
                    size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                    &mut returned,
                    null_mut(),
                )
            };
            if ok == 0 {
                unsafe { CloseHandle(handle) };
                return Err(os_error("NTFS 볼륨 정보 읽기 실패"));
            }
            let record = data.BytesPerFileRecordSegment as usize;
            if !(512..=65536).contains(&record)
                || !record.is_power_of_two()
                || data.BytesPerCluster == 0
                || data.MftValidDataLength <= 0
            {
                unsafe { CloseHandle(handle) };
                return Err("지원하지 않는 NTFS 볼륨 형식입니다.".into());
            }
            Ok(Self {
                handle,
                data,
                drive,
            })
        }
        fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, String> {
            let mut returned = 0;
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    code,
                    if input.is_empty() {
                        null()
                    } else {
                        input.as_ptr().cast()
                    },
                    input.len() as u32,
                    output.as_mut_ptr().cast(),
                    output.len() as u32,
                    &mut returned,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(os_error("NTFS 제어 요청 실패"));
            }
            Ok(returned as usize)
        }
        fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), String> {
            if offset > i64::MAX as u64 {
                return Err("NTFS 읽기 위치 오버플로".into());
            }
            if unsafe { SetFilePointerEx(self.handle, offset as i64, null_mut(), FILE_BEGIN) } == 0
            {
                return Err(os_error("NTFS 읽기 위치 설정 실패"));
            }
            let mut done = 0;
            while done < buffer.len() {
                let mut read = 0;
                if unsafe {
                    ReadFile(
                        self.handle,
                        buffer[done..].as_mut_ptr(),
                        (buffer.len() - done).min(u32::MAX as usize) as u32,
                        &mut read,
                        null_mut(),
                    )
                } == 0
                {
                    return Err(os_error("NTFS MFT 읽기 실패"));
                }
                if read == 0 {
                    return Err("NTFS MFT가 예기치 않게 끝났습니다.".into());
                }
                done += read as usize;
            }
            Ok(())
        }
        fn record_if_exists(&self, frn: u64) -> Result<Option<Vec<u8>>, String> {
            let number = frn & FRN_MASK;
            let mut out = vec![0; self.data.BytesPerFileRecordSegment as usize + 16];
            let mut last_error = String::new();
            for _ in 0..3 {
                let len =
                    self.ioctl(FSCTL_GET_NTFS_FILE_RECORD, &number.to_le_bytes(), &mut out)?;
                if len < 12 {
                    return Err("잘린 NTFS 파일 응답입니다.".into());
                }
                if u64_at(&out, 0).map(|x| x & FRN_MASK) != Some(number) {
                    return Ok(None);
                }
                let bytes = u32_at(&out, 8).ok_or("잘린 NTFS 파일 응답")? as usize;
                let mut record = out
                    .get(12..12 + bytes)
                    .filter(|_| 12 + bytes <= len)
                    .ok_or("잘린 NTFS 파일 응답")?
                    .to_vec();
                match normalize_ioctl_record(&mut record) {
                    Ok(()) => return Ok(Some(record)),
                    Err(error) => last_error = error,
                }
            }
            Err(format!(
                "NTFS 파일 레코드 {number} 읽기 실패 (3회 확인): {last_error}"
            ))
        }
        fn file_record(&self, frn: u64) -> Result<Vec<u8>, String> {
            self.record_if_exists(frn)?
                .ok_or_else(|| "요청한 NTFS 파일 레코드가 더 이상 없습니다.".into())
        }
        fn attribute_list(&self, attribute: &[u8]) -> Result<Vec<u8>, String> {
            if let Some(value) = resident(attribute) {
                return Ok(value.to_vec());
            }
            let size = u64_at(attribute, 48).ok_or("잘린 NTFS 속성 목록")?;
            if size > 16 * 1024 * 1024 {
                return Err("NTFS 속성 목록이 너무 큽니다.".into());
            }
            let mut value = Vec::with_capacity(size as usize);
            for run in parse_runs(attribute)? {
                let bytes = run
                    .clusters
                    .checked_mul(self.data.BytesPerCluster as u64)
                    .ok_or("NTFS 속성 목록 크기 오버플로")?;
                if bytes > 16 * 1024 * 1024 {
                    return Err("NTFS 속성 목록이 너무 큽니다.".into());
                }
                let mut b = vec![0; bytes as usize];
                self.read_at(run.lcn * self.data.BytesPerCluster as u64, &mut b)?;
                value.extend_from_slice(&b);
            }
            if value.len() < size as usize {
                return Err("잘린 NTFS 속성 목록입니다.".into());
            }
            value.truncate(size as usize);
            Ok(value)
        }
        fn complete_record(&self, number: u64) -> Result<Option<Parsed>, String> {
            let Some(mut record) = self.record_if_exists(number)? else {
                return Ok(None);
            };
            let Some(mut parsed) = parse_record(&record, number & FRN_MASK)? else {
                return Ok(None);
            };
            if parsed.base != 0 {
                record = self.file_record(parsed.base)?;
                parsed = parse_record(&record, parsed.base & FRN_MASK)?
                    .ok_or("NTFS 기본 레코드가 사라졌습니다.")?;
            }
            let mut ids = HashSet::new();
            for attr in attributes(&record)? {
                if u32_at(attr, 0) != Some(0x20) {
                    continue;
                }
                let list = self.attribute_list(attr)?;
                let mut p = 0;
                while p + 26 <= list.len() {
                    let len = u16_at(&list, p + 4).unwrap() as usize;
                    if len < 26 || len > list.len() - p {
                        return Err("손상된 NTFS 속성 목록입니다.".into());
                    }
                    let frn = u64_at(&list, p + 16).unwrap();
                    if frn != parsed.frn {
                        ids.insert(frn);
                    }
                    p += len;
                }
            }
            for frn in ids {
                let record = self.file_record(frn)?;
                if let Some(mut extra) = parse_record(&record, frn & FRN_MASK)? {
                    if extra.base != parsed.frn {
                        return Err("NTFS 확장 레코드 참조가 변경되었습니다.".into());
                    }
                    parsed.names.append(&mut extra.names);
                    if extra.size.is_some() {
                        parsed.size = extra.size;
                    }
                }
            }
            Ok(Some(parsed))
        }
        fn journal(&self) -> Option<(u64, i64, i64)> {
            let mut b = [0; 128];
            let len = self.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], &mut b).ok()?;
            if len < 56 {
                return None;
            }
            Some((
                u64_at(&b, 0)?,
                i64_at(&b, 16)?,
                i64_at(&b, 24)?.max(i64_at(&b, 8)?),
            ))
        }
        fn changed_batch(
            &self,
            snapshot: &Snapshot,
            limit: usize,
            cancel: &AtomicBool,
        ) -> Result<(HashSet<u64>, i64), String> {
            let (id, target, lowest) = self.journal().ok_or("USN 변경저널을 읽을 수 없습니다.")?;
            if snapshot.journal_id == 0
                || id != snapshot.journal_id
                || snapshot.next_usn < lowest
                || snapshot.next_usn > target
            {
                return Err("USN 저널이 변경되거나 보존 범위를 벗어났습니다.".into());
            }
            let mut next = snapshot.next_usn;
            let mut changes = HashSet::new();
            if next == target {
                return Ok((changes, next));
            }
            let mut buffer = vec![0; 1024 * 1024];
            while next < target {
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                let input = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: next,
                    ReasonMask: u32::MAX,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: id,
                };
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&input as *const READ_USN_JOURNAL_DATA_V0).cast::<u8>(),
                        size_of::<READ_USN_JOURNAL_DATA_V0>(),
                    )
                };
                let len = self.ioctl(FSCTL_READ_USN_JOURNAL, bytes, &mut buffer)?;
                if len < 8 {
                    return Err("잘린 USN 변경 응답입니다.".into());
                }
                let cursor = i64_at(&buffer, 0).unwrap();
                if cursor <= next {
                    return Err("USN 변경 읽기가 진행되지 않습니다.".into());
                }
                let mut pos = 8;
                while pos < len {
                    let record_len = u32_at(&buffer, pos).ok_or("잘린 USN 레코드")? as usize;
                    if record_len < 60
                        || record_len > len - pos
                        || u16_at(&buffer, pos + 4) != Some(2)
                    {
                        return Err("지원하지 않는 USN 레코드 형식입니다.".into());
                    }
                    // Beyond the captured cursor will be handled on the next run.
                    if i64_at(&buffer, pos + 24).unwrap() < target {
                        changes.insert(u64_at(&buffer, pos + 8).unwrap());
                    }
                    pos += record_len;
                }
                next = cursor;
                // A large backlog is drained in bounded batches. Quantity is
                // never treated as evidence that the journal was lost.
                if changes.len() >= limit {
                    return Ok((changes, next.min(target)));
                }
            }
            Ok((changes, target))
        }
        fn runs(&self) -> Result<Vec<Run>, String> {
            let base = self.file_record(0)?;
            let mut runs = Vec::new();
            let mut extension_ids = HashSet::new();
            let mut attribute_list = Vec::new();
            for attr in attributes(&base)? {
                if u32_at(attr, 0) == Some(0x80) && attr[9] == 0 {
                    runs.extend(parse_runs(attr)?);
                }
                if u32_at(attr, 0) == Some(0x20) {
                    if let Some(value) = resident(attr) {
                        attribute_list.extend_from_slice(value);
                    } else {
                        let size = u64_at(attr, 48).ok_or("잘린 MFT 속성 목록")?;
                        if size > 16 * 1024 * 1024 {
                            return Err("MFT 속성 목록이 너무 큽니다.".into());
                        }
                        let clusters = self.data.BytesPerCluster as usize;
                        for run in parse_runs(attr)? {
                            let mut b =
                                vec![0; (run.clusters as usize * clusters).min(16 * 1024 * 1024)];
                            self.read_at(run.lcn * clusters as u64, &mut b)?;
                            attribute_list.extend_from_slice(&b);
                        }
                        attribute_list.truncate(size as usize);
                    }
                }
            }
            let mut p = 0;
            while p + 26 <= attribute_list.len() {
                let kind = u32_at(&attribute_list, p).unwrap();
                if kind == u32::MAX || kind == 0 {
                    break;
                }
                let len = u16_at(&attribute_list, p + 4).unwrap() as usize;
                if len < 26 || len > attribute_list.len() - p {
                    return Err("손상된 MFT 속성 목록입니다.".into());
                }
                if kind == 0x80 && attribute_list[p + 6] == 0 {
                    let frn = u64_at(&attribute_list, p + 16).unwrap();
                    if frn & FRN_MASK != 0 {
                        extension_ids.insert(frn);
                    }
                }
                p += len;
            }
            for frn in extension_ids {
                let extension = self.file_record(frn)?;
                for attr in attributes(&extension)? {
                    if u32_at(attr, 0) == Some(0x80) && attr[9] == 0 {
                        runs.extend(parse_runs(attr)?);
                    }
                }
            }
            runs.sort_unstable_by_key(|r| r.vcn);
            runs.dedup_by_key(|r| r.vcn);
            let mut end = 0;
            for run in &runs {
                if run.vcn != end {
                    return Err("MFT 데이터 런이 연속되지 않습니다.".into());
                }
                end = run
                    .vcn
                    .checked_add(run.clusters)
                    .ok_or("MFT 데이터 런 오버플로")?;
            }
            if end.saturating_mul(self.data.BytesPerCluster as u64)
                < self.data.MftValidDataLength as u64
            {
                return Err("MFT 데이터 런 목록이 불완전합니다.".into());
            }
            Ok(runs)
        }
        fn scan(
            &self,
            cancel: &AtomicBool,
            progress: &impl Fn(ScanProgress),
            started: Instant,
        ) -> Result<Snapshot, String> {
            let captured = self.journal();
            let mut snapshot = Snapshot {
                drive: self.drive,
                serial: self.data.VolumeSerialNumber as u64,
                journal_id: captured.map(|j| j.0).unwrap_or(0),
                next_usn: captured.map(|j| j.1).unwrap_or(0),
                ..Snapshot::default()
            };
            let record_size = self.data.BytesPerFileRecordSegment as usize;
            let cluster = self.data.BytesPerCluster as u64;
            let total = self.data.MftValidDataLength as u64;
            // The MFT includes unused slots. Reserve conservatively, bounded by
            // its valid byte length; the helper releases all buffers on exit.
            snapshot
                .nodes
                .reserve((total / record_size as u64).min(5_000_000) as usize / 2);
            let mut extensions = Vec::new();
            let mut nameless_bases = HashMap::new();
            let mut buffer = vec![0; 4 * 1024 * 1024];
            let mut last = Instant::now();
            for run in self.runs()? {
                let mut offset = run.vcn * cluster;
                let end = ((run.vcn + run.clusters) * cluster).min(total);
                while offset < end {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("인덱싱을 취소했습니다.".into());
                    }
                    let size = (end - offset).min(buffer.len() as u64) as usize;
                    self.read_at(
                        run.lcn * cluster + (offset - run.vcn * cluster),
                        &mut buffer[..size],
                    )?;
                    for (i, record) in buffer[..size].chunks_exact_mut(record_size).enumerate() {
                        let number = offset / record_size as u64 + i as u64;
                        if record.get(..4) != Some(b"FILE") {
                            continue;
                        }
                        let parsed = if fixup(record).is_ok() {
                            parse_record(record, number)
                        } else {
                            self.file_record(number)
                                .and_then(|b| parse_record(&b, number))
                        };
                        match parsed {
                            Ok(Some(parsed)) if parsed.base != 0 => extensions.push(parsed),
                            Ok(Some(parsed)) => {
                                if parsed.names.iter().any(|n| n.namespace != 2) {
                                    snapshot.add(&parsed)?;
                                } else {
                                    nameless_bases.insert(parsed.frn, parsed);
                                }
                            }
                            Ok(None) => {}
                            Err(_) => snapshot.skipped += 1,
                        }
                    }
                    offset += size as u64;
                    if last.elapsed().as_millis() >= 150 {
                        progress(ScanProgress {
                            entries: snapshot.nodes.len(),
                            folders: 0,
                            skipped: snapshot.skipped,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                        last = Instant::now();
                    }
                }
            }
            merge_extensions(&mut snapshot, nameless_bases, extensions)?;
            // Capture-before-scan plus replay closes the concurrent scan window.
            if snapshot.journal_id != 0 {
                self.replay(&mut snapshot, cancel)?;
            }
            snapshot.nodes.shrink_to_fit();
            snapshot.names.shrink_to_fit();
            Ok(snapshot)
        }
        fn replay(&self, snapshot: &mut Snapshot, cancel: &AtomicBool) -> Result<usize, String> {
            let (changes, next) = self.changed_batch(snapshot, usize::MAX, cancel)?;
            if changes.is_empty() {
                snapshot.next_usn = next;
                return Ok(0);
            }
            let numbers: HashSet<u64> = changes.iter().map(|f| f & FRN_MASK).collect();
            // Query current records first: a deleted slot may have been reused.
            // Old names are removed only after every metadata query succeeds or
            // proves the slot gone, rather than on an ambiguous IOCTL failure.
            let mut refreshed = Vec::new();
            let mut refreshed_ids = HashSet::new();
            for number in &numbers {
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                if let Some(parsed) = self.complete_record(*number)? {
                    if refreshed_ids.insert(parsed.frn) {
                        refreshed.push(parsed);
                    }
                }
            }
            let mut affected = numbers;
            for parsed in &refreshed {
                affected.insert(parsed.frn & FRN_MASK);
            }
            // NTFS need not emit a directory USN record when a child changes
            // its membership and therefore its last-write time. Refresh both
            // sides of moves, plus parents of deleted records, before advancing
            // the checkpoint; refreshing only child FRNs leaves stale dates.
            let parents = affected_parent_references(snapshot, &affected, &refreshed);
            for parent in parents {
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                if refreshed_ids.contains(&parent) {
                    continue;
                }
                if let Some(parsed) = self.complete_record(parent)? {
                    if parsed.frn == parent && parsed.is_dir && refreshed_ids.insert(parent) {
                        affected.insert(parent & FRN_MASK);
                        refreshed.push(parsed);
                    }
                }
            }
            let mut changes_by_slot = HashMap::with_capacity(affected.len());
            changes_by_slot.extend(affected.into_iter().map(|slot| (slot, None)));
            for parsed in refreshed {
                changes_by_slot.insert(parsed.frn & FRN_MASK, Some(parsed));
            }
            merge_records(snapshot, &changes_by_slot)?;
            snapshot.next_usn = next;
            Ok(changes.len())
        }

        /// Some base records put every $FILE_NAME, or their unnamed $DATA,
        /// into attribute-list extension records. Fill only these exceptions
        /// through NTFS itself instead of issuing millions of file queries.
        fn hydrate_incomplete(
            &self,
            snapshot: &mut Snapshot,
            cancel: &AtomicBool,
            progress: &impl Fn(ScanProgress),
            started: Instant,
        ) -> Result<usize, String> {
            let mut queried = HashSet::new();
            let mut hydrated = 0;
            for _ in 0..256 {
                let directories: HashSet<u64> = snapshot
                    .nodes
                    .iter()
                    .filter(|n| n.flags & NODE_DIRECTORY != 0)
                    .map(|n| n.frn)
                    .collect();
                let mut pending = HashSet::new();
                for node in &snapshot.nodes {
                    if !directories.contains(&node.parent) && !queried.contains(&node.parent) {
                        pending.insert(node.parent);
                    }
                    if node.flags & NODE_DIRECTORY == 0
                        && node.size == MISSING_SIZE
                        && !queried.contains(&node.frn)
                    {
                        pending.insert(node.frn);
                    }
                }
                if pending.is_empty() {
                    break;
                }
                let mut replacements = Vec::new();
                let mut replaced = HashSet::new();
                for frn in pending {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("인덱싱을 취소했습니다.".into());
                    }
                    queried.insert(frn);
                    if let Some(parsed) = self.complete_record(frn)? {
                        // A reused slot must never reconnect an old subtree to
                        // an unrelated directory with the same record number.
                        if parsed.frn == frn && replaced.insert(frn) {
                            if !parsed.names.iter().any(|n| n.namespace != 2) {
                                return Err(
                                    "NTFS 확장 파일명 정보를 완전히 읽을 수 없습니다.".into()
                                );
                            }
                            replacements.push(parsed);
                        }
                    }
                    if queried.len() % 200 == 0 {
                        progress(ScanProgress {
                            entries: snapshot.nodes.len(),
                            folders: directories.len(),
                            skipped: snapshot.skipped,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                }
                if !replacements.is_empty() {
                    hydrated += replacements.len();
                    let edits = replacements
                        .into_iter()
                        .map(|p| (p.frn & FRN_MASK, Some(p)))
                        .collect();
                    merge_records(snapshot, &edits)?;
                }
            }
            // Reclaim capacity left by a full MFT enumeration even if USN
            // hydration did not have any metadata to replace.
            snapshot.nodes.shrink_to(snapshot.nodes.len() + 16_384);
            snapshot.names.shrink_to_fit();
            snapshot.times.0.shrink_to_fit();
            Ok(hydrated)
        }
    }

    fn normalized(path: &str) -> String {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }
    fn child(path: &str, ancestor: &str) -> bool {
        path == ancestor
            || path
                .strip_prefix(ancestor)
                .is_some_and(|s| s.starts_with('\\'))
    }
    fn roots_by_drive(roots: &[PathBuf]) -> Result<HashMap<u8, Vec<String>>, String> {
        let mut grouped: HashMap<u8, Vec<String>> = HashMap::new();
        for root in roots {
            let absolute = std::fs::canonicalize(root)
                .map_err(|e| format!("검색 폴더를 열 수 없습니다: {e}"))?;
            let text = absolute.to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            let bytes = text.as_bytes();
            if bytes.len() < 3 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
                return Err("NTFS 고속 검색은 로컬 드라이브에서만 지원합니다.".into());
            }
            grouped
                .entry(bytes[0].to_ascii_uppercase())
                .or_default()
                .push(normalized(text));
        }
        if grouped.is_empty() {
            return Err("검색할 드라이브가 없습니다.".into());
        }
        Ok(grouped)
    }

    // For a whole drive each parent is a directory record, without path-based
    // scope checks. Build the compact tree directly, preserving public folder
    // and row order even when a child is encountered before the parent.
    fn append_volume(index: &mut Index, snapshot: &Snapshot, root: &str) -> Result<bool, String> {
        const NONE: u32 = u32::MAX;
        struct Dir {
            source: usize,
            node: u32,
            folder: u32,
        }
        let n = snapshot.nodes.len();
        if !(65_536..=10_000_000).contains(&n) {
            return Ok(false);
        }
        // Only directories need a slot. Sparse file numbers (including the
        // replay fixture) must neither allocate an unbounded map nor disable it.
        let limit = (n * 3).min(16_000_000);
        let max = snapshot
            .nodes
            .iter()
            .rev()
            .find(|node| node.flags & NODE_DIRECTORY != 0)
            .map_or(5, |v| (v.frn & FRN_MASK) as usize)
            .max(5);
        if max > limit {
            return Ok(false);
        }
        let mut map = vec![NONE; max + 1];
        let mut dirs = Vec::with_capacity(n / 6);
        for (source, v) in snapshot.nodes.iter().enumerate() {
            let slot = (v.frn & FRN_MASK) as usize;
            if v.flags & NODE_DIRECTORY != 0 || slot == 5 {
                if slot > max {
                    return Ok(false);
                }
                if map[slot] != NONE {
                    // Multiple names of one directory share the first FRN,
                    // just as the general by_frn.entry(...).or_insert path.
                    let prior: &Dir = &dirs[map[slot] as usize];
                    if snapshot.nodes[prior.source].frn != v.frn {
                        return Ok(false);
                    }
                    continue;
                }
                map[slot] = dirs.len() as u32;
                dirs.push(Dir {
                    source,
                    node: NONE,
                    folder: NONE,
                });
            }
        }
        let Some(&root_dir) = map.get(5).filter(|&&id| id != NONE) else {
            return Ok(false);
        };
        struct Tree<'a> {
            source: &'a Snapshot,
            dirs: Vec<Dir>,
            map: Vec<u32>,
            root: u32,
        }
        impl Tree<'_> {
            fn lookup(&self, frn: u64) -> Option<usize> {
                let id = *self.map.get((frn & FRN_MASK) as usize)? as usize;
                let dir = self.dirs.get(id)?;
                (self.source.nodes[dir.source].frn == frn).then_some(id)
            }
            fn resolve(
                &mut self,
                id: usize,
                folders: &mut crate::model::FolderStore,
                depth: u16,
            ) -> Option<u32> {
                let dir = &self.dirs[id];
                if dir.node != NONE {
                    return Some(dir.node);
                }
                if depth > 256 {
                    return None;
                }
                let node = &self.source.nodes[dir.source];
                if node.parent == node.frn || node.flags & NODE_REPARSE != 0 {
                    return None;
                }
                let parent = self.lookup(node.parent)?;
                let previous = self.resolve(parent, folders, depth + 1)?;
                let next = folders.append_ntfs_node(
                    previous,
                    previous != self.root,
                    self.source.name(node),
                );
                self.dirs[id].node = next;
                Some(next)
            }
        }
        let folders = &mut index.folders;
        let root_node = folders.append_ntfs_node(NONE, false, root);
        dirs[root_dir as usize].node = root_node;
        let mut tree = Tree {
            source: snapshot,
            dirs,
            map,
            root: root_node,
        };
        let mut writer = index.entries.bulk_writer(n, snapshot.names.len());
        let mut last = None;
        for node in &snapshot.nodes {
            if node.frn & FRN_MASK < 16 {
                continue;
            }
            let parent = if let Some((_, id)) = last.filter(|&(v, _)| v == node.parent) {
                id
            } else if let Some(id) = tree.lookup(node.parent) {
                last = Some((node.parent, id));
                id
            } else {
                index.skipped += 1;
                continue;
            };
            let Some(parent_node) = tree.resolve(parent, folders, 0) else {
                index.skipped += 1;
                continue;
            };
            if tree.dirs[parent].folder == NONE {
                tree.dirs[parent].folder = folders.publish_ntfs_node(parent_node)?;
            }
            let name = snapshot.name(node);
            let is_dir = node.flags & NODE_DIRECTORY != 0;
            writer.push(EntryView {
                name,
                parent: tree.dirs[parent].folder,
                size: (!is_dir && node.size != MISSING_SIZE).then_some(node.size),
                created: snapshot.times.optional(node.created),
                modified: snapshot.times.optional(node.modified),
                is_dir,
            });
            if is_dir && node.flags & NODE_REPARSE == 0 {
                let child = tree.map[(node.frn & FRN_MASK) as usize] as usize;
                let dir = &mut tree.dirs[child];
                if dir.node == NONE {
                    dir.node =
                        folders.append_ntfs_node(parent_node, parent_node != root_node, name);
                }
                if dir.folder == NONE {
                    dir.folder = folders.publish_ntfs_node(dir.node)?;
                }
            }
        }
        index.skipped += snapshot.skipped;
        Ok(true)
    }

    pub(super) fn append_index(
        index: &mut Index,
        snapshot: &Snapshot,
        roots: &[String],
    ) -> Result<(), String> {
        let root = format!("{}:\\", snapshot.drive as char);
        let whole_volume = roots.len() == 1 && roots[0] == normalized(&root);
        if whole_volume && append_volume(index, snapshot, &root)? {
            return Ok(());
        }
        append_index_reference(index, snapshot, roots, root, whole_volume)
    }
    fn append_index_reference(
        index: &mut Index,
        snapshot: &Snapshot,
        roots: &[String],
        root: String,
        whole_volume: bool,
    ) -> Result<(), String> {
        #[derive(Clone, Copy)]
        enum Scope {
            Inside,
            Outside,
            Ancestor,
            Overlap,
        }
        fn scope_of(path: &str, roots: &[String]) -> Scope {
            let key = normalized(path);
            let inside = roots.iter().any(|r| child(&key, r));
            let ancestor = roots.iter().any(|r| *r != key && child(r, &key));
            match (inside, ancestor) {
                (true, false) => Scope::Inside,
                (false, false) => Scope::Outside,
                (false, true) => Scope::Ancestor,
                (true, true) => Scope::Overlap,
            }
        }
        struct Directory {
            source: usize,
            path: Option<String>,
            folder: Option<u32>,
            scope: Option<Scope>,
        }
        let root_ref = snapshot
            .nodes
            .iter()
            .find(|n| n.frn & FRN_MASK == 5)
            .map(|n| n.frn)
            .ok_or("NTFS 루트 디렉터리가 없습니다.")?;
        let mut by_frn = HashMap::new();
        let mut dirs = Vec::new();
        for (source, node) in snapshot.nodes.iter().enumerate() {
            if node.flags & NODE_DIRECTORY != 0 || node.frn == root_ref {
                by_frn.entry(node.frn).or_insert_with(|| {
                    let id = dirs.len();
                    dirs.push(Directory {
                        source,
                        path: None,
                        folder: None,
                        scope: None,
                    });
                    id
                });
            }
        }
        let root_dir = &mut dirs[by_frn[&root_ref]];
        root_dir.scope = Some(if whole_volume {
            Scope::Inside
        } else {
            scope_of(&root, roots)
        });
        root_dir.path = Some(root);
        fn join(parent: &str, name: &str) -> String {
            let mut path = String::with_capacity(parent.len() + 1 + name.len());
            path.push_str(parent);
            if !parent.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(name);
            path
        }
        fn resolve(
            id: usize,
            snapshot: &Snapshot,
            by_frn: &HashMap<u64, usize>,
            dirs: &mut [Directory],
            roots: &[String],
            depth: usize,
        ) -> Option<Scope> {
            if let Some(scope) = dirs[id].scope {
                return Some(scope);
            }
            if depth > 256 {
                return None;
            }
            let node = &snapshot.nodes[dirs[id].source];
            if node.parent == node.frn {
                return None;
            }
            // Do not index entries below junction/symlink directories.
            if node.flags & NODE_REPARSE != 0 {
                return None;
            }
            let parent = *by_frn.get(&node.parent)?;
            let parent_scope = resolve(parent, snapshot, by_frn, dirs, roots, depth + 1)?;
            // Validate links and depth even in excluded branches. Once a
            // branch is outside every root, its descendants need no paths.
            let scope = if matches!(parent_scope, Scope::Outside) {
                Scope::Outside
            } else {
                let path = join(dirs[parent].path.as_deref()?, snapshot.name(node));
                let scope = match parent_scope {
                    Scope::Ancestor | Scope::Overlap => scope_of(&path, roots),
                    other => other,
                };
                if !matches!(scope, Scope::Outside) {
                    dirs[id].path = Some(path);
                }
                scope
            };
            dirs[id].scope = Some(scope);
            Some(scope)
        }
        let mut last_parent = None;
        for node in &snapshot.nodes {
            if node.frn & FRN_MASK < 16 {
                continue;
            }
            let id = if let Some((_, id)) = last_parent.filter(|&(frn, _)| frn == node.parent) {
                id
            } else if let Some(&id) = by_frn.get(&node.parent) {
                last_parent = Some((node.parent, id));
                id
            } else {
                index.skipped += 1;
                continue;
            };
            let Some(scope) = dirs[id]
                .scope
                .or_else(|| resolve(id, snapshot, &by_frn, &mut dirs, roots, 0))
            else {
                index.skipped += 1;
                continue;
            };
            if matches!(scope, Scope::Outside) {
                continue;
            }
            let directory = &mut dirs[id];
            let parent = directory.path.as_deref().unwrap();
            let name = snapshot.name(node);
            let is_dir = node.flags & NODE_DIRECTORY != 0;
            if !whole_volume {
                // All ordinary children of a directory share scope. Only a
                // nested configured root itself is excluded from its ancestor.
                let check_full = match scope {
                    Scope::Outside => unreachable!(),
                    Scope::Ancestor if !name.contains(['/', '\\']) => continue,
                    Scope::Ancestor | Scope::Overlap => true,
                    // Slash-only raw names can normalize back to the parent.
                    Scope::Inside => {
                        name.is_empty()
                            || (name.ends_with(['/', '\\'])
                                && name.bytes().all(|b| b == b'/' || b == b'\\'))
                    }
                };
                if check_full {
                    let key = normalized(&join(parent, name));
                    if !roots.iter().any(|r| child(&key, r)) || roots.contains(&key) {
                        continue;
                    }
                }
            }
            let folder = if let Some(folder) = directory.folder {
                folder
            } else {
                let folder = u32::try_from(index.folders.len())
                    .map_err(|_| "NTFS 폴더 수가 너무 많습니다.")?;
                index.folders.push(parent.to_owned());
                directory.folder = Some(folder);
                folder
            };
            index.entries.push_view(EntryView {
                name,
                parent: folder,
                size: (!is_dir && node.size != MISSING_SIZE).then_some(node.size),
                created: snapshot.times.optional(node.created),
                modified: snapshot.times.optional(node.modified),
                is_dir,
            });
            if is_dir && node.flags & NODE_REPARSE == 0 {
                let child_id = by_frn[&node.frn];
                if dirs[child_id].folder.is_some() {
                    continue;
                }
                // Preserve public folder order, including empty directories.
                let folder = u32::try_from(index.folders.len())
                    .map_err(|_| "NTFS 폴더 수가 너무 많습니다.")?;
                index
                    .folders
                    .push(join(dirs[id].path.as_deref().unwrap(), name));
                dirs[child_id].folder = Some(folder);
            }
        }
        index.skipped += snapshot.skipped;
        Ok(())
    }

    struct LiveVolume {
        snapshot: Snapshot,
        pending: HashMap<u64, Option<Parsed>>,
        retry_at: Instant,
    }
    /// The service keeps the MFT snapshot resident. USN batches only replace
    /// changed records in an overlay; full-vector merging happens at checkpoints.
    pub struct ResidentIndex {
        volumes: HashMap<u8, LiveVolume>,
        roots: Vec<PathBuf>,
        excluded: Vec<PathBuf>,
        dirty: bool,
        pub changed_records: u64,
        pub full_scans: u64,
        caught_up: bool,
        failures: HashMap<u8, Instant>,
        raw_dirty: bool,
        private_roots: Vec<PathBuf>,
        public_changes: HashMap<String, crate::resident_delta::Change>,
        delta_dirty: bool,
        structural: bool,
        // A directory move changes paths even for descendants with no USN
        // record. Keep those branches at their last published state, without
        // delaying independent changes on the rest of the volume.
        deferred_trees: HashSet<String>,
    }
    impl ResidentIndex {
        pub fn new(roots: Vec<PathBuf>, excluded: Vec<PathBuf>, sidecar: Option<&Path>) -> Self {
            let snapshots = sidecar
                .and_then(|p| load_snapshots(p).ok())
                .unwrap_or_default();
            Self {
                volumes: snapshots
                    .into_iter()
                    .map(|snapshot| {
                        (
                            snapshot.drive,
                            LiveVolume {
                                snapshot,
                                pending: HashMap::new(),
                                retry_at: Instant::now(),
                            },
                        )
                    })
                    .collect(),
                roots,
                excluded,
                dirty: false,
                changed_records: 0,
                full_scans: 0,
                caught_up: false,
                failures: HashMap::new(),
                raw_dirty: false,
                private_roots: Vec::new(),
                public_changes: HashMap::new(),
                delta_dirty: false,
                structural: false,
                deferred_trees: HashSet::new(),
            }
        }
        pub fn configure(&mut self, roots: Vec<PathBuf>, excluded: Vec<PathBuf>) {
            if self.roots != roots || self.excluded != excluded {
                self.roots = roots;
                self.excluded = excluded;
                self.dirty = true;
                self.structural = true;
            }
        }
        pub fn rebuild(&mut self) {
            self.volumes.clear();
            self.dirty = true;
            self.structural = true;
        }
        pub fn dirty(&self) -> bool {
            self.dirty
        }
        pub fn caught_up(&self) -> bool {
            self.caught_up
        }
        pub fn raw_dirty(&self) -> bool {
            self.raw_dirty
        }
        pub fn delta_dirty(&self) -> bool {
            self.delta_dirty
        }
        pub fn memory_pressure(&self) -> bool {
            self.public_changes.len() > 32_768
                || self
                    .public_changes
                    .values()
                    .map(|c| c.path.len() + 256)
                    .sum::<usize>()
                    > 8 * 1024 * 1024
        }
        pub fn needs_checkpoint(&self) -> bool {
            !self.can_publish_delta() || !self.deferred_trees.is_empty()
        }
        pub fn can_publish_delta(&self) -> bool {
            !self.structural
                && self.public_changes.len() <= 32_768
                && self
                    .public_changes
                    .values()
                    .map(|c| c.path.len() + c.entry.as_ref().map_or(0, |e| e.name.len()) + 256)
                    .sum::<usize>()
                    <= 8 * 1024 * 1024
        }
        fn collect_changes(
            &mut self,
            changes: Vec<crate::resident_delta::Change>,
            deferred: Vec<String>,
        ) {
            for tree in deferred {
                if self.deferred_trees.len() >= 4096 {
                    self.structural = true;
                    break;
                }
                self.deferred_trees.insert(tree.to_lowercase());
            }
            for change in changes {
                let key = change.path.to_lowercase();
                if !self.deferred_trees.is_empty()
                    && (self.deferred_trees.contains(&key)
                        || key
                            .match_indices('\\')
                            .any(|(at, _)| self.deferred_trees.contains(&key[..at])))
                {
                    continue;
                }
                self.delta_dirty = true;
                self.public_changes.insert(key, change);
            }
        }
        pub fn delta(
            &self,
            base: u128,
            revision: u128,
            updated: u64,
        ) -> crate::resident_delta::Delta {
            crate::resident_delta::Delta {
                base,
                revision,
                updated,
                request_id: 0,
                changes: self.public_changes.values().cloned().collect(),
            }
        }
        pub fn delta_published(&mut self) {
            self.delta_dirty = false;
        }
        pub fn set_private_roots(&mut self, roots: Vec<PathBuf>) {
            self.private_roots = roots;
        }
        pub fn poll(
            &mut self,
            cancel: &AtomicBool,
            mut report: impl FnMut(&str, serde_json::Value),
        ) -> Result<(), String> {
            let grouped = roots_by_drive(&self.roots)?;
            self.caught_up = true;
            self.volumes.retain(|drive, _| grouped.contains_key(drive));
            for &drive in grouped.keys() {
                if self
                    .failures
                    .get(&drive)
                    .is_some_and(|until| Instant::now() < *until)
                {
                    self.caught_up = false;
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                if self
                    .volumes
                    .get(&drive)
                    .is_some_and(|v| Instant::now() < v.retry_at)
                {
                    self.caught_up = false;
                    continue;
                }
                let volume = match Volume::open(drive) {
                    Ok(volume) => volume,
                    Err(error) => {
                        self.failures
                            .insert(drive, Instant::now() + std::time::Duration::from_secs(30));
                        self.caught_up = false;
                        if let Some(state) = self.volumes.get_mut(&drive) {
                            state.retry_at = Instant::now() + std::time::Duration::from_secs(30);
                        }
                        report(
                            "volume_unavailable",
                            serde_json::json!({"drive":(drive as char).to_string(),"reason":error}),
                        );
                        continue;
                    }
                };
                let journal = volume.journal();
                let rebuild_reason = match self.volumes.get(&drive) {
                    None => Some("initial_index"),
                    Some(v) if v.snapshot.serial != volume.data.VolumeSerialNumber as u64 => {
                        Some("volume_replaced")
                    }
                    Some(v)
                        if journal.is_some_and(|(id, next, low)| {
                            v.snapshot.journal_id != id
                                || v.snapshot.next_usn < low
                                || v.snapshot.next_usn > next
                        }) =>
                    {
                        Some("journal_gap")
                    }
                    _ => None,
                };
                if let Some(reason) = rebuild_reason {
                    report(
                        "volume_rebuild_started",
                        serde_json::json!({"drive":(drive as char).to_string(),"reason":reason}),
                    );
                    // Replace only this drive, and only after a successful scan.
                    match volume.scan(cancel, &|_| {}, Instant::now()) {
                        Ok(mut snapshot) => {
                            volume.hydrate_incomplete(
                                &mut snapshot,
                                cancel,
                                &|_| {},
                                Instant::now(),
                            )?;
                            self.volumes.insert(
                                drive,
                                LiveVolume {
                                    snapshot,
                                    pending: HashMap::new(),
                                    retry_at: Instant::now(),
                                },
                            );
                            self.dirty = true;
                            self.structural = true;
                            self.full_scans += 1;
                        }
                        Err(error) => {
                            self.failures
                                .insert(drive, Instant::now() + std::time::Duration::from_secs(30));
                            self.caught_up = false;
                            report(
                                "volume_rebuild_failed",
                                serde_json::json!({"drive":(drive as char).to_string(),"reason":error}),
                            );
                            continue;
                        }
                    }
                }
                let Some(state) = self.volumes.get_mut(&drive) else {
                    continue;
                };
                if journal.is_none() || state.snapshot.journal_id == 0 {
                    self.caught_up = false;
                    state.retry_at = Instant::now() + std::time::Duration::from_secs(30);
                    report(
                        "journal_unavailable",
                        serde_json::json!({"drive":(drive as char).to_string()}),
                    );
                    continue;
                }
                match Self::replay_batch(
                    &volume,
                    state,
                    cancel,
                    &self.roots,
                    &self.excluded,
                    &self.private_roots,
                ) {
                    Ok((count, relevant, raw_changed, public_changes, deferred)) => {
                        self.changed_records += count as u64;
                        self.dirty |= relevant;
                        self.raw_dirty |= raw_changed;
                        self.caught_up &=
                            journal.is_some_and(|(_, target, _)| state.snapshot.next_usn >= target);
                        if state.pending.len() >= 65_536 {
                            merge_pending(state)?;
                        }
                        self.collect_changes(public_changes, deferred);
                    }
                    Err(error) => {
                        self.caught_up = false;
                        state.retry_at = Instant::now() + std::time::Duration::from_secs(30);
                        report(
                            "journal_retry",
                            serde_json::json!({"drive":(drive as char).to_string(),"reason":error}),
                        );
                    }
                }
            }
            Ok(())
        }
        fn replay_batch(
            volume: &Volume,
            state: &mut LiveVolume,
            cancel: &AtomicBool,
            roots: &[PathBuf],
            excluded: &[PathBuf],
            private_roots: &[PathBuf],
        ) -> Result<
            (
                usize,
                bool,
                bool,
                Vec<crate::resident_delta::Change>,
                Vec<String>,
            ),
            String,
        > {
            let (changes, next) = volume.changed_batch(&state.snapshot, 4096, cancel)?;
            if changes.is_empty() {
                state.snapshot.next_usn = next;
                return Ok((0, false, false, Vec::new(), Vec::new()));
            }
            let mut updates = HashMap::new();
            let mut parents = HashSet::new();
            let mut relevant = false;
            for reference in &changes {
                let number = reference & FRN_MASK;
                if let Some(old) = live_record(state, number) {
                    for name in &old.names {
                        parents.insert(name.parent);
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                let parsed = volume.complete_record(number)?;
                if let Some(p) = &parsed {
                    for name in &p.names {
                        parents.insert(name.parent);
                    }
                }
                stage_record(&mut updates, number, parsed);
            }
            for parent in parents {
                if updates.contains_key(&(parent & FRN_MASK)) {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("인덱싱을 취소했습니다.".into());
                }
                if let Some(parsed) = volume.complete_record(parent)? {
                    if parsed.frn == parent && parsed.is_dir {
                        updates.insert(parent & FRN_MASK, Some(parsed));
                    }
                }
            }
            // CLOSE/security/duplicate journal records often do not change
            // searchable metadata. Advance the cursor without publishing again.
            updates.retain(|number, value| {
                !same_visible_record(live_record(state, *number).as_ref(), value.as_ref())
            });
            updates.retain(|number, value| {
                let old = live_record(state, *number);
                let private =
                    |p: Option<&Parsed>| p.is_none_or(|p| record_private(state, p, private_roots));
                !private(old.as_ref()) || !private(value.as_ref())
            });
            let raw_changed = !updates.is_empty();
            let mut public_changes = Vec::new();
            let mut structure_candidates = HashSet::new();
            let mut deferred = Vec::new();
            for number in updates.keys() {
                let old = live_record(state, *number);
                let new = updates.get(number).and_then(|r| r.as_ref());
                let (defer_old, defer_new) = deferred_sides(old.as_ref(), new);
                if defer_new {
                    structure_candidates.insert(*number);
                }
                if let Some(old) = old {
                    let entries = public_records(state, &old, roots, excluded);
                    if defer_old {
                        deferred.extend(entries.iter().map(|(path, _)| path.clone()));
                    }
                    public_changes.extend(
                        entries
                            .into_iter()
                            .map(|(path, _)| crate::resident_delta::Change { path, entry: None }),
                    );
                }
            }
            // All reads succeeded before the cursor or overlay is advanced.
            let numbers: Vec<u64> = updates.keys().copied().collect();
            state.pending.extend(updates);
            for number in numbers {
                if let Some(record) = live_record(state, number) {
                    let entries = public_records(state, &record, roots, excluded);
                    if structure_candidates.contains(&number) {
                        deferred.extend(entries.iter().map(|(path, _)| path.clone()));
                    }
                    public_changes.extend(entries.into_iter().map(|(path, entry)| {
                        crate::resident_delta::Change {
                            path,
                            entry: Some(entry),
                        }
                    }));
                }
            }
            state.snapshot.next_usn = next;
            relevant |= !public_changes.is_empty();
            Ok((
                changes.len(),
                relevant,
                raw_changed,
                public_changes,
                deferred,
            ))
        }
        pub fn checkpoint(&mut self, output: &Path) -> Result<usize, String> {
            let grouped = roots_by_drive(&self.roots)?;
            if grouped
                .keys()
                .any(|drive| !self.volumes.contains_key(drive))
            {
                return Err("일부 드라이브가 준비되지 않아 기존 목록을 유지합니다.".into());
            }
            let mut index = Index {
                roots: self
                    .roots
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                built_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
                ..Index::default()
            };
            let mut drives: Vec<u8> = self.volumes.keys().copied().collect();
            drives.sort_unstable();
            for drive in drives {
                let state = self.volumes.get_mut(&drive).unwrap();
                merge_pending(state)?;
                if let Some(roots) = grouped.get(&drive) {
                    append_index(&mut index, &state.snapshot, roots)?;
                }
            }
            crate::exclusions::FolderExclusions::new(&self.excluded).apply(&mut index);
            index.compact();
            // The caller publishes a generation manifest only after both files
            // are durable, so a crash cannot pair new USNs with an old index.
            save_snapshot_refs(
                &output.with_extension("ntfs.bin"),
                self.volumes.values().map(|v| &v.snapshot),
            )?;
            crate::cache::save(output, &index)?;
            self.dirty = false;
            self.raw_dirty = false;
            self.public_changes.clear();
            if self.public_changes.capacity() > 4096 {
                self.public_changes.shrink_to(256);
            }
            self.delta_dirty = false;
            self.structural = false;
            self.deferred_trees.clear();
            Ok(index.len())
        }
        pub fn checkpoint_unchanged(
            &mut self,
            output: &Path,
            previous: &Path,
        ) -> Result<(), String> {
            for state in self.volumes.values_mut() {
                merge_pending(state)?;
            }
            save_snapshot_refs(
                &output.with_extension("ntfs.bin"),
                self.volumes.values().map(|v| &v.snapshot),
            )?;
            std::fs::hard_link(previous, output).map_err(|e| e.to_string())?;
            self.raw_dirty = false;
            Ok(())
        }
    }
    // complete_record follows an attribute-list extension to its base. A
    // former file slot may now be that extension and must lose its old row.
    // Never place the base under the extension's number, even transiently.
    fn stage_record(
        updates: &mut HashMap<u64, Option<Parsed>>,
        number: u64,
        parsed: Option<Parsed>,
    ) {
        updates.entry(number).or_insert(None);
        if let Some(record) = parsed {
            updates.insert(record.frn & FRN_MASK, Some(record));
        }
    }

    fn merge_pending(state: &mut LiveVolume) -> Result<(), String> {
        if state.pending.is_empty() {
            return Ok(());
        }
        merge_records(&mut state.snapshot, &state.pending)?;
        state.pending.clear();
        if state.pending.capacity() > 8192 {
            state.pending.shrink_to(4096);
        }
        Ok(())
    }
    fn merge_records(
        snapshot: &mut Snapshot,
        pending: &HashMap<u64, Option<Parsed>>,
    ) -> Result<(), String> {
        // Every name (including hard links) of an affected slot is replaced
        // as a group. Finish fallible parsing and allocation before editing
        // the old rows, so a failure leaves the overlay usable.
        let mut edits: Vec<_> = pending.iter().collect();
        edits.sort_unstable_by_key(|(id, _)| **id);
        let mut delta = Snapshot::default();
        let mut ranges = Vec::new();
        let mut last = 0;
        let mut removed = 0;
        for (id, record) in edits {
            let from = last
                + matching_run(snapshot.nodes.len() - last, |i| {
                    snapshot.nodes[last + i].frn & FRN_MASK < *id
                });
            let end = from
                + matching_run(snapshot.nodes.len() - from, |i| {
                    snapshot.nodes[from + i].frn & FRN_MASK == *id
                });
            if end > from {
                ranges.push(from..end);
                removed += end - from;
            }
            last = end;
            if let Some(record) = record {
                if record.frn & FRN_MASK != *id {
                    return Err("NTFS 레코드 번호 불일치".into());
                }
                delta.add(record)?;
            }
        }
        let new_len = snapshot.nodes.len() - removed + delta.nodes.len();
        if new_len > 10_000_000 || snapshot.names.len() + delta.names.len() > u32::MAX as usize {
            return Err("NTFS 저장 한도 초과".into());
        }
        let nodes = &mut snapshot.nodes;
        if new_len > nodes.capacity() {
            nodes
                .try_reserve_exact(new_len - nodes.len() + 16_384)
                .map_err(|e| e.to_string())?;
        }
        let mut names = Vec::new();
        names
            .try_reserve_exact(snapshot.names.len() + delta.names.len())
            .map_err(|e| e.to_string())?;
        // Delta offsets are already relative to this prefix. Remap survivors
        // once, discarding names and exceptional times of deleted files.
        names.extend_from_slice(&delta.names);
        let mut source = 0;
        let mut target = 0;
        for removed in ranges
            .into_iter()
            .chain(std::iter::once(nodes.len()..nodes.len()))
        {
            if target != source {
                nodes.copy_within(source..removed.start, target);
            }
            target += removed.start - source;
            source = removed.end;
        }
        nodes.truncate(target);
        for node in nodes.iter_mut() {
            let old = node.name as usize;
            node.name = names.len() as u32;
            names.extend_from_slice(&snapshot.names[old..old + node.name_len as usize]);
            if (WIDE..u32::MAX).contains(&node.created) {
                node.created = delta.times.encode(snapshot.times.decode(node.created));
            }
            if (WIDE..u32::MAX).contains(&node.modified) {
                node.modified = delta.times.encode(snapshot.times.decode(node.modified));
            }
        }
        if names.capacity().saturating_sub(names.len()) > 8 * 1024 * 1024 {
            names.shrink_to_fit();
        }
        snapshot.names = names;
        snapshot.times = delta.times;
        merge_tail(nodes, delta.nodes);
        if nodes.capacity().saturating_sub(nodes.len()) > 262144 {
            nodes.shrink_to(new_len + 16384);
        }
        Ok(())
    }
    fn live_record(state: &LiveVolume, number: u64) -> Option<Parsed> {
        if let Some(value) = state.pending.get(&(number & FRN_MASK)) {
            return value.clone();
        }
        let snapshot = &state.snapshot;
        let start = snapshot
            .nodes
            .partition_point(|n| (n.frn & FRN_MASK) < (number & FRN_MASK));
        let node = snapshot
            .nodes
            .get(start)
            .filter(|n| (n.frn & FRN_MASK) == (number & FRN_MASK))?;
        let nodes = snapshot.nodes[start..]
            .iter()
            .take_while(|n| (n.frn & FRN_MASK) == (number & FRN_MASK));
        Some(Parsed {
            frn: node.frn,
            is_dir: node.flags & NODE_DIRECTORY != 0,
            is_reparse: node.flags & NODE_REPARSE != 0,
            size: (node.size != MISSING_SIZE).then_some(node.size),
            created: snapshot.times.optional(node.created),
            modified: snapshot.times.optional(node.modified),
            names: nodes
                .map(|n| FileName {
                    parent: n.parent,
                    namespace: 1,
                    name: snapshot.name(n).to_owned(),
                })
                .collect(),
            ..Parsed::default()
        })
    }
    fn visible_names(p: &Parsed) -> Vec<(u64, &str)> {
        let mut names: Vec<_> = p
            .names
            .iter()
            .filter(|n| n.namespace != 2)
            .map(|n| (n.parent, n.name.as_str()))
            .collect();
        names.sort_unstable();
        names
    }
    // A reused MFT slot is a deletion and a separate creation. A new
    // directory cannot inherit the previous occupant's descendants.
    fn deferred_sides(old: Option<&Parsed>, new: Option<&Parsed>) -> (bool, bool) {
        if let (Some(a), Some(b)) = (old, new)
            && a.frn == b.frn
            && a.is_dir
            && b.is_dir
        {
            let relink = a.is_reparse != b.is_reparse || visible_names(a) != visible_names(b);
            return (relink, relink);
        }
        (
            old.is_some_and(|p| p.is_dir),
            new.is_some_and(|p| p.is_dir && p.is_reparse),
        )
    }
    fn same_visible_record(a: Option<&Parsed>, b: Option<&Parsed>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.frn == b.frn
                    && a.is_dir == b.is_dir
                    && a.is_reparse == b.is_reparse
                    && a.size == b.size
                    && a.created == b.created
                    && a.modified == b.modified
                    && visible_names(a) == visible_names(b)
            }
            _ => false,
        }
    }
    fn live_directory(state: &LiveVolume, reference: u64, depth: usize) -> Option<String> {
        if depth > 256 {
            return None;
        }
        if reference & FRN_MASK == 5 {
            return Some(format!("{}:\\", state.snapshot.drive as char));
        }
        let parsed = live_record(state, reference)?;
        if parsed.frn != reference || !parsed.is_dir || parsed.is_reparse {
            return None;
        }
        let name = parsed.names.iter().find(|n| n.namespace != 2)?;
        let parent = live_directory(state, name.parent, depth + 1)?;
        Some(format!(
            "{}{}{}",
            parent,
            if parent.ends_with('\\') { "" } else { "\\" },
            name.name
        ))
    }
    fn record_private(state: &LiveVolume, record: &Parsed, roots: &[PathBuf]) -> bool {
        let rules = crate::exclusions::FolderExclusions::new(roots);
        record
            .names
            .iter()
            .filter(|n| n.namespace != 2)
            .all(|name| {
                live_directory(state, name.parent, 0)
                    .is_some_and(|parent| rules.matches(&PathBuf::from(parent).join(&name.name)))
            })
    }
    fn public_records(
        state: &LiveVolume,
        record: &Parsed,
        roots: &[PathBuf],
        excluded: &[PathBuf],
    ) -> Vec<(String, crate::model::Entry)> {
        if record.frn & FRN_MASK < 16 {
            return Vec::new();
        }
        let rules = crate::exclusions::FolderExclusions::new(excluded);
        record
            .names
            .iter()
            .filter(|n| n.namespace != 2)
            .filter_map(|name| {
                let parent = live_directory(state, name.parent, 0)?;
                let path = PathBuf::from(parent).join(&name.name);
                let key = normalized(&path.to_string_lossy());
                if rules.matches(&path)
                    || !roots.iter().any(|root| {
                        let root = normalized(&root.to_string_lossy());
                        key != root && child(&key, &root)
                    })
                {
                    return None;
                }
                Some((
                    path.to_string_lossy().into_owned(),
                    crate::model::Entry {
                        name: name.name.clone(),
                        parent: 0,
                        size: if record.is_dir { None } else { record.size },
                        created: record.created,
                        modified: record.modified,
                        is_dir: record.is_dir,
                    },
                ))
            })
            .collect()
    }
    #[cfg(test)]
    fn record_in_scope(
        state: &LiveVolume,
        record: &Parsed,
        roots: &[PathBuf],
        excluded: &[PathBuf],
    ) -> bool {
        let exclusions = crate::exclusions::FolderExclusions::new(excluded);
        record
            .names
            .iter()
            .filter(|n| n.namespace != 2)
            .any(|name| {
                let Some(parent) = live_directory(state, name.parent, 0) else {
                    return false;
                };
                let path = PathBuf::from(parent).join(&name.name);
                !exclusions.matches(&path)
                    && roots.iter().any(|root| {
                        child(
                            &normalized(&path.to_string_lossy()),
                            &normalized(&root.to_string_lossy()),
                        )
                    })
            })
    }

    pub fn run(
        roots: &[PathBuf],
        excluded_folders: &[PathBuf],
        output: &Path,
        cancel: &AtomicBool,
        progress: impl Fn(ScanProgress),
        rebuild: bool,
    ) -> Result<FastReport, String> {
        let started = Instant::now();
        let exclusions = crate::exclusions::FolderExclusions::new(excluded_folders);
        let grouped = roots_by_drive(roots)?;
        let sidecar = output.with_extension("ntfs.bin");
        let mut timings = FastTimings::default();
        let phase = Instant::now();
        let mut snapshots = if rebuild {
            Vec::new()
        } else {
            super::load_snapshots(&sidecar).unwrap_or_default()
        };
        timings.load_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let mut index = Index {
            roots: roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            built_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            ..Index::default()
        };
        let mut replayed = 0;
        let mut rebuilt = 0;
        let mut changed = 0;
        let mut hydrated = 0;
        let mut drives: Vec<_> = grouped.keys().copied().collect();
        drives.sort_unstable();
        // Retain only requested volumes. Snapshot data is transient in helper.
        snapshots.retain(|s| grouped.contains_key(&s.drive));
        for drive in drives {
            let phase = Instant::now();
            let volume = Volume::open(drive)?;
            let position = snapshots.iter().position(|s| {
                s.drive == drive && s.serial == volume.data.VolumeSerialNumber as u64
            });
            let ready = position.and_then(|i| match volume.replay(&mut snapshots[i], cancel) {
                Ok(count) => {
                    changed += count;
                    replayed += 1;
                    Some(i)
                }
                Err(_) => None,
            });
            let position = if let Some(i) = ready {
                i
            } else {
                snapshots.retain(|s| s.drive != drive);
                snapshots.push(volume.scan(cancel, &progress, started)?);
                rebuilt += 1;
                snapshots.len() - 1
            };
            timings.replay_ms += phase.elapsed().as_secs_f64() * 1000.0;
            let phase = Instant::now();
            hydrated +=
                volume.hydrate_incomplete(&mut snapshots[position], cancel, &progress, started)?;
            timings.hydrate_ms += phase.elapsed().as_secs_f64() * 1000.0;
            let phase = Instant::now();
            append_index(&mut index, &snapshots[position], &grouped[&drive])?;
            timings.build_ms += phase.elapsed().as_secs_f64() * 1000.0;
        }
        exclusions.apply(&mut index);
        index.scan_ms = started.elapsed().as_millis() as u64;
        index.compact();
        let phase = Instant::now();
        super::save_snapshots(&sidecar, &snapshots)?;
        timings.sidecar_save_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        crate::cache::save(output, &index)?;
        timings.cache_save_ms = phase.elapsed().as_secs_f64() * 1000.0;
        progress(ScanProgress {
            entries: index.entries.len(),
            folders: index.folders.len(),
            skipped: index.skipped,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
        Ok(FastReport {
            entries: index.entries.len(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            replayed_volumes: replayed,
            rebuilt_volumes: rebuilt,
            changed_records: changed,
            hydrated_records: hydrated,
            source: "NTFS MFT + USN",
            timings,
        })
    }

    #[cfg(test)]
    mod checkpoint_profile {
        include!("ntfs_profile.rs");
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn a_reused_slot_does_not_turn_a_new_directory_into_a_move() {
            let item = |seq: u64, name: &str, is_dir| Parsed {
                frn: (seq << 48) | 42,
                is_dir,
                names: vec![FileName {
                    parent: 5,
                    namespace: 1,
                    name: name.into(),
                }],
                ..Parsed::default()
            };
            let file = item(1, "old.txt", false);
            let old = item(1, "old", true);
            let moved = item(1, "moved", true);
            let fresh = item(2, "fresh", true);
            assert_eq!(deferred_sides(Some(&file), Some(&fresh)), (false, false));
            assert_eq!(deferred_sides(Some(&old), Some(&fresh)), (true, false));
            assert_eq!(deferred_sides(Some(&old), Some(&moved)), (true, true));
            assert_eq!(deferred_sides(Some(&old), Some(&old)), (false, false));
            assert_eq!(deferred_sides(None, Some(&fresh)), (false, false));
            assert_eq!(deferred_sides(Some(&old), None), (true, false));
        }

        #[test]
        fn reused_slot_becoming_an_extension_removes_old_name_and_merges_base_once() {
            let seq = 1_u64 << 48;
            let file = |id, name: &str| Parsed {
                frn: seq | id,
                names: vec![FileName {
                    parent: seq | 5,
                    namespace: 1,
                    name: name.into(),
                }],
                ..Parsed::default()
            };
            for slots in [[27, 42], [42, 27]] {
                let mut snapshot = Snapshot::default();
                snapshot.add(&file(27, "old-base")).unwrap();
                snapshot.add(&file(42, "deleted-file")).unwrap();
                let mut updates = HashMap::new();
                for slot in slots {
                    stage_record(&mut updates, slot, Some(file(27, "new-name")));
                }
                assert!(updates[&42].is_none());
                merge_records(&mut snapshot, &updates).unwrap();
                assert_eq!(snapshot.nodes.len(), 1);
                assert_eq!(snapshot.nodes[0].frn, seq | 27);
                assert_eq!(snapshot.name(&snapshot.nodes[0]), "new-name");
            }
        }

        #[test]
        fn pending_directory_move_does_not_block_unrelated_saves() {
            let mut index = ResidentIndex::new(vec![r"C:\".into()], vec![], None);
            let change = |path: &str| crate::resident_delta::Change {
                path: path.into(),
                entry: None,
            };
            index.collect_changes(
                vec![change(r"C:\old"), change(r"C:\new"), change(r"C:\old\file")],
                vec![r"C:\old".into(), r"C:\new".into()],
            );
            assert!(index.needs_checkpoint());
            assert!(!index.delta_dirty());
            index.collect_changes(
                vec![change(r"C:\NEW\folder\file"), change(r"C:\newer\file")],
                Vec::new(),
            );
            assert!(index.can_publish_delta() && index.delta_dirty());
            let delta = index.delta(15, 16, 17);
            assert_eq!(delta.changes.len(), 1);
            assert_eq!(delta.changes[0].path, r"C:\newer\file");
            index.delta_published();
            assert!(index.needs_checkpoint());
            index.rebuild();
            assert!(!index.can_publish_delta());
        }

        #[test]
        fn resident_overlay_resolves_parent_moves_and_ignores_duplicate_metadata() {
            let seq = 1_u64 << 48;
            let mut snapshot = Snapshot {
                drive: b'C',
                ..Snapshot::default()
            };
            for (id, parent, name, directory) in [
                (5, 5, ".", true),
                (10, 5, "old", true),
                (20, 10, "file.txt", false),
            ] {
                snapshot
                    .add(&Parsed {
                        frn: id | seq,
                        is_dir: directory,
                        names: vec![FileName {
                            parent: parent | seq,
                            namespace: 1,
                            name: name.into(),
                        }],
                        size: Some(7),
                        ..Parsed::default()
                    })
                    .unwrap();
            }
            let mut state = LiveVolume {
                snapshot,
                pending: HashMap::new(),
                retry_at: Instant::now(),
            };
            let file = live_record(&state, 20).unwrap();
            let mut duplicate = file.clone();
            duplicate.names[0].namespace = 3;
            duplicate.names.push(FileName {
                parent: 10 | seq,
                namespace: 2,
                name: "FILE~1.TXT".into(),
            });
            assert!(same_visible_record(Some(&file), Some(&duplicate)));
            duplicate.modified = Some(22);
            assert!(!same_visible_record(Some(&file), Some(&duplicate)));
            let mut parent = live_record(&state, 10).unwrap();
            parent.names[0].name = "new".into();
            state.pending.insert(10, Some(parent));
            assert_eq!(live_directory(&state, 10 | seq, 0).unwrap(), "C:\\new");
            assert!(record_in_scope(&state, &file, &["C:\\new".into()], &[]));
            assert!(record_private(&state, &file, &["C:\\new".into()]));
            let mut linked = file.clone();
            linked.names.push(FileName {
                parent: 5 | seq,
                namespace: 1,
                name: "public.txt".into(),
            });
            assert!(!record_private(&state, &linked, &["C:\\new".into()]));
            assert!(!record_in_scope(
                &state,
                &file,
                &["C:\\".into()],
                &["C:\\new".into()]
            ));
            state.pending.insert(10, None);
            assert!(live_directory(&state, 10 | seq, 0).is_none());
            merge_pending(&mut state).unwrap();
            assert!(live_record(&state, 10).is_none());
            assert!(live_record(&state, 20).is_some());
            assert!(state.pending.is_empty());
        }
        #[test]
        fn directory_links_hardlinks_and_scope_reconstruct_without_following_junctions() {
            let seq = 1_u64 << 48;
            let mut s = Snapshot {
                drive: b'C',
                ..Snapshot::default()
            };
            for (number, parent, name, is_dir, is_reparse) in [
                (5, 5, ".", true, false),
                (100, 5, "자료", true, false),
                (200, 100, "보고서.txt", false, false),
                (200, 5, "다른 이름.txt", false, false),
                (300, 5, "junction", true, true),
                (400, 300, "not-followed.txt", false, false),
            ] {
                s.add(&Parsed {
                    frn: number | seq,
                    is_dir,
                    is_reparse,
                    names: vec![FileName {
                        parent: parent | seq,
                        namespace: 1,
                        name: name.into(),
                    }],
                    created: Some(100),
                    modified: Some(200),
                    size: Some(42),
                    ..Parsed::default()
                })
                .unwrap();
            }
            let mut index = Index::default();
            append_index(&mut index, &s, &["c:".into()]).unwrap();
            assert_eq!(index.entries.len(), 4);
            assert!(!index.entries.iter().any(|e| e.name == "not-followed.txt"));
            let row = index
                .entries
                .iter()
                .position(|e| e.name == "보고서.txt")
                .unwrap();
            assert_eq!(index.full_path(row), "C:\\자료\\보고서.txt");
            assert_eq!(index.entry(row).modified, Some(200));
            assert!(index.folders.iter().any(|p| p == "C:\\자료"));
            let mut generic = Index::default();
            append_index(&mut generic, &s, &["c:".into(), "c:\\unused".into()]).unwrap();
            let materialize = |index: &Index| {
                (0..index.len())
                    .map(|row| {
                        let e = index.entry(row);
                        (
                            index.full_path(row),
                            e.size,
                            e.created,
                            e.modified,
                            e.is_dir,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(materialize(&index), materialize(&generic));
            let mut overlapping = Index::default();
            append_index(&mut overlapping, &s, &["c:".into(), "c:\\자료".into()]).unwrap();
            assert_eq!(overlapping.len(), 3);
            assert!(!overlapping.entries.iter().any(|e| e.name == "자료"));
            let mut scoped = Index::default();
            append_index(&mut scoped, &s, &["c:\\자료".into()]).unwrap();
            assert_eq!(scoped.entries.len(), 1);
            assert_eq!(scoped.entry(0).name, "보고서.txt");
        }

        #[test]
        fn scoped_directory_cache_preserves_rows_for_nested_roots_links_and_missing_parents() {
            let mut snapshot = Snapshot {
                drive: b'C',
                ..Default::default()
            };
            for (frn, parent, name, dir, reparse) in [
                (5, 5, ".", true, false),
                (41, 40, "early.txt", false, false),
                (40, 30, "nested", true, false),
                (30, 5, "DaTa", true, false),
                (41, 30, "alias.txt", false, false),
                (42, 5, r"DaTa\odd.txt", false, false),
                (43, 30, "/", false, false),
                (50, 5, "database", true, false),
                (51, 50, "else.txt", false, false),
                (52, 30, "jump", true, true),
                (53, 52, "hidden", false, false),
                (60, 61, "cycle", true, false),
                (61, 60, "back", true, false),
                (62, 99, "orphan", false, false),
            ] {
                snapshot
                    .add(&Parsed {
                        frn,
                        is_dir: dir,
                        is_reparse: reparse,
                        names: vec![FileName {
                            parent,
                            namespace: 1,
                            name: name.into(),
                        }],
                        ..Default::default()
                    })
                    .unwrap();
            }
            let mut all = Index::default();
            append_index(&mut all, &snapshot, &["c:".into()]).unwrap();
            assert_eq!(all.skipped, 4);
            for scope in [
                vec![r"c:\data".to_string()],
                vec![r"c:\data\nested".to_string()],
                vec![r"c:\data".to_string(), r"c:\data\nested".to_string()],
                vec!["c:".to_string(), r"c:\data".to_string()],
            ] {
                let mut filtered = Index::default();
                append_index(&mut filtered, &snapshot, &scope).unwrap();
                let expected: Vec<_> = (0..all.len())
                    .map(|row| all.full_path(row))
                    .filter(|path| {
                        let key = normalized(path);
                        scope.iter().any(|r| child(&key, r)) && !scope.contains(&key)
                    })
                    .collect();
                assert_eq!(
                    (0..filtered.len())
                        .map(|row| filtered.full_path(row))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(filtered.skipped, all.skipped);
            }
        }
    }
}

#[cfg(windows)]
pub use win::{ResidentIndex, run};
#[cfg(not(windows))]
pub fn run(
    _: &[PathBuf],
    _: &[PathBuf],
    _: &Path,
    _: &AtomicBool,
    _: impl Fn(ScanProgress),
    _: bool,
) -> Result<FastReport, String> {
    Err("Windows 전용 기능입니다.".into())
}

// Bounded binary sidecar. GUI processes never read it; only the short-lived
// helper loads records needed to reconstruct directory moves and hard links.
// Keep two short, initialized wire buffers in circulation. The reader can
// fill the next block while the consumer packs timestamps in record order.
// No full-size 48-byte copy is needed, and exception IDs stay deterministic.
fn read_nodes(
    input: &mut (impl std::io::Read + Send),
    n: usize,
) -> Result<(Vec<Node>, Times), String> {
    const BLOCK: usize = 16_384;
    let mut nodes = Vec::with_capacity(n + n.min(BLOCK));
    let mut times = Times::default();
    let mut last = 0;
    let mut append = |chunk: &mut [DiskNode]| -> Result<(), String> {
        for d in chunk {
            #[cfg(target_endian = "big")]
            d.swap_bytes();
            let slot = d.frn & FRN_MASK;
            if slot < last {
                return Err("NTFS 레코드 순서 오류".into());
            }
            last = slot;
            nodes.push(Node {
                frn: d.frn,
                parent: d.parent,
                size: d.size,
                name: d.name,
                name_len: d.name_len,
                flags: d.flags,
                created: times.encode(d.created),
                modified: times.encode(d.modified),
            });
        }
        Ok(())
    };
    fn fill(input: &mut impl std::io::Read, block: &mut [DiskNode]) -> Result<(), String> {
        // repr(C) with padding-free integer fields. Partial reads are never decoded.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                block.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(block),
            )
        };
        input.read_exact(bytes).map_err(|e| e.to_string())
    }
    if n <= BLOCK * 2 {
        let mut block = vec![DiskNode::default(); n.min(BLOCK)];
        for start in (0..n).step_by(BLOCK) {
            let next = &mut block[..(n - start).min(BLOCK)];
            fill(input, next)?;
            append(next)?;
        }
    } else {
        std::thread::scope(|scope| -> Result<(), String> {
            let (recycle, empty) = std::sync::mpsc::channel();
            let (send, filled) = std::sync::mpsc::channel();
            let reader = std::thread::Builder::new()
                .name("ntfs-snapshot-reader".into())
                .spawn_scoped(scope, move || -> Result<(), String> {
                    for start in (0..n).step_by(BLOCK) {
                        let mut block: Vec<DiskNode> = if start < BLOCK * 2 {
                            vec![DiskNode::default(); BLOCK]
                        } else if let Ok(b) = empty.recv() {
                            b
                        } else {
                            break; // The consumer rejected an earlier block.
                        };
                        block.truncate((n - start).min(BLOCK));
                        fill(input, &mut block)?;
                        if send.send(block).is_err() {
                            break;
                        }
                    }
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
            for mut block in filled {
                append(&mut block)?;
                let _ = recycle.send(block);
            }
            reader.join().map_err(|_| "NTFS 레코드 읽기 실패")?
        })?;
    }
    Ok((nodes, times))
}
fn load_snapshots(path: &Path) -> Result<Vec<Snapshot>, String> {
    use std::io::{BufReader, Read};
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut remaining = file.metadata().map_err(|e| e.to_string())?.len();
    if remaining > 1024 * 1024 * 1024 {
        return Err("NTFS 상태 파일이 너무 큽니다.".into());
    }
    // Keep the buffer smaller than the wire blocks so read_exact can bypass it.
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    fn read<const N: usize>(r: &mut impl Read, left: &mut u64) -> Result<[u8; N], String> {
        if *left < N as u64 {
            return Err("잘린 NTFS 상태 파일".into());
        }
        let mut b = [0; N];
        r.read_exact(&mut b).map_err(|e| e.to_string())?;
        *left -= N as u64;
        Ok(b)
    }
    if read::<8>(&mut reader, &mut remaining)? != *b"QFMFT003" {
        return Err("지원하지 않는 NTFS 상태 파일".into());
    }
    let count = u32::from_le_bytes(read(&mut reader, &mut remaining)?) as usize;
    if count > 26 {
        return Err("NTFS 볼륨 수가 올바르지 않습니다.".into());
    }
    let mut snapshots = Vec::new();
    for _ in 0..count {
        let drive = read::<1>(&mut reader, &mut remaining)?[0];
        if !drive.is_ascii_uppercase() {
            return Err("NTFS 드라이브 이름 오류".into());
        }
        let serial = u64::from_le_bytes(read(&mut reader, &mut remaining)?);
        let journal_id = u64::from_le_bytes(read(&mut reader, &mut remaining)?);
        let next_usn = i64::from_le_bytes(read(&mut reader, &mut remaining)?);
        let skipped = u64::from_le_bytes(read(&mut reader, &mut remaining)?);
        let n = u32::from_le_bytes(read(&mut reader, &mut remaining)?) as usize;
        let bytes = u32::from_le_bytes(read(&mut reader, &mut remaining)?) as usize;
        if n > 10_000_000 || bytes > 512 * 1024 * 1024 || n as u64 * 48 + bytes as u64 > remaining {
            return Err("NTFS 상태 파일 크기 오류".into());
        }
        let (nodes, times) = read_nodes(&mut reader, n)?;
        remaining -= n as u64 * 48;
        let mut names = vec![0; bytes];
        reader.read_exact(&mut names).map_err(|e| e.to_string())?;
        remaining -= bytes as u64;
        let clean_pool = std::str::from_utf8(&names)
            .ok()
            .filter(|_| memchr::memchr3(b'\\', b'/', 0, &names).is_none());
        let check = |node: &Node| -> Result<(), &'static str> {
            let start = node.name as usize;
            let end = start
                .checked_add(node.name_len as usize)
                .ok_or("NTFS 이름 범위 오류")?;
            if let Some(pool) = clean_pool {
                pool.get(start..end).ok_or("NTFS 이름 범위 오류")?;
            } else {
                // Unused bytes can remain after journal updates. Validate
                // every referenced slice even when the pool has unused gaps.
                let name = names
                    .get(start..end)
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .ok_or("NTFS 이름 범위 오류")?;
                if memchr::memchr3(b'\\', b'/', 0, name.as_bytes()).is_some() {
                    return Err("NTFS 이름 오류");
                }
            }
            if start == end {
                return Err("NTFS 이름 오류");
            }
            Ok(())
        };
        if n >= 32_768 {
            use rayon::prelude::*;
            nodes.par_iter().with_min_len(8192).try_for_each(check)?;
        } else {
            nodes.iter().try_for_each(check)?;
        }
        snapshots.push(Snapshot {
            times,
            drive,
            serial,
            journal_id,
            next_usn,
            nodes,
            names,
            skipped,
        });
    }
    if remaining != 0 {
        return Err("NTFS 상태 파일에 추가 데이터가 있습니다.".into());
    }
    Ok(snapshots)
}
fn save_snapshots(path: &Path, snapshots: &[Snapshot]) -> Result<(), String> {
    save_snapshot_refs(path, snapshots.iter())
}
fn save_snapshot_refs<'a>(
    path: &Path,
    snapshots: impl Iterator<Item = &'a Snapshot>,
) -> Result<(), String> {
    let snapshots: Vec<&Snapshot> = snapshots.collect();
    use std::io::{BufWriter, Write};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let temporary = path.with_extension(format!("ntfs.tmp.{}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let mut w = BufWriter::with_capacity(1024 * 1024, file);
        w.write_all(b"QFMFT003")?;
        w.write_all(&(snapshots.len() as u32).to_le_bytes())?;
        for s in snapshots {
            w.write_all(&[s.drive])?;
            w.write_all(&s.serial.to_le_bytes())?;
            w.write_all(&s.journal_id.to_le_bytes())?;
            w.write_all(&s.next_usn.to_le_bytes())?;
            w.write_all(&s.skipped.to_le_bytes())?;
            w.write_all(&(s.nodes.len() as u32).to_le_bytes())?;
            w.write_all(&(s.names.len() as u32).to_le_bytes())?;
            let mut encoded = Vec::with_capacity(s.nodes.len().min(16384));
            for block in s.nodes.chunks(16384) {
                encoded.clear();
                encoded.extend(block.iter().map(|n| DiskNode {
                    frn: n.frn,
                    parent: n.parent,
                    name: n.name,
                    name_len: n.name_len,
                    flags: n.flags,
                    size: n.size,
                    created: s.times.decode(n.created),
                    modified: s.times.decode(n.modified),
                }));
                #[cfg(target_endian = "big")]
                encoded.iter_mut().for_each(DiskNode::swap_bytes);
                // QFMFT003 uses complete, padding-free 48-byte wire records.
                let bytes = unsafe {
                    std::slice::from_raw_parts(encoded.as_ptr().cast::<u8>(), encoded.len() * 48)
                };
                w.write_all(bytes)?;
            }
            w.write_all(&s.names)?;
        }
        w.flush()?;
        w.get_ref().sync_all()?;
        drop(w);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| format!("NTFS 상태 저장 실패: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_sidecar_layout_round_trips_and_checks_name_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "hyperfinder-sidecar-layout-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("old.bin");
        let output = dir.join("new.bin");
        let mut wire = b"QFMFT003".to_vec();
        wire.extend(1u32.to_le_bytes());
        wire.push(b'C');
        for value in [710u64, 9347, 19, 17] {
            wire.extend(value.to_le_bytes());
        }
        wire.extend(1u32.to_le_bytes());
        let name = "가.pdf".as_bytes();
        wire.extend((name.len() as u32).to_le_bytes());
        wire.extend(0x000a_0000_0000_0021u64.to_le_bytes());
        wire.extend(91u64.to_le_bytes());
        let offset_at = wire.len();
        wire.extend(0u32.to_le_bytes());
        wire.extend((name.len() as u16).to_le_bytes());
        wire.extend(2u16.to_le_bytes());
        wire.extend(12_345_678_901u64.to_le_bytes());
        wire.extend((-812_345i64).to_le_bytes());
        wire.extend(1_723_456_789i64.to_le_bytes());
        wire.extend(name);
        std::fs::write(&source, &wire).unwrap();
        let snapshots = load_snapshots(&source).unwrap();
        let node = snapshots[0].nodes[0];
        assert_eq!(
            (
                node.parent,
                node.size,
                snapshots[0].times.decode(node.created),
                snapshots[0].times.decode(node.modified)
            ),
            (91, 12_345_678_901, -812_345, 1_723_456_789)
        );
        assert_eq!(snapshots[0].name(&node), "가.pdf");
        save_snapshots(&output, &snapshots).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), wire);
        wire[offset_at..offset_at + 4].copy_from_slice(&1u32.to_le_bytes());
        wire[offset_at + 4..offset_at + 6].copy_from_slice(&2u16.to_le_bytes());
        std::fs::write(&source, &wire).unwrap();
        assert!(load_snapshots(&source).is_err());
        wire[offset_at..offset_at + 4].copy_from_slice(&3u32.to_le_bytes());
        let end = wire.len();
        wire[end - 4] = b'/';
        std::fs::write(&source, &wire).unwrap();
        assert!(load_snapshots(&source).is_err());
        std::fs::remove_file(source).unwrap();
        std::fs::remove_file(output).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    #[ignore = "opt-in read-only snapshot benchmark; writes only a unique private fixture"]
    fn snapshot_io_benchmark() {
        let source =
            PathBuf::from(std::env::var_os("QF_SNAPSHOT_BENCH_SOURCE").expect("source snapshot"));
        let folder = PathBuf::from(
            std::env::var_os("QF_SNAPSHOT_BENCH_DIR").expect("private output directory"),
        );
        std::fs::create_dir_all(&folder).unwrap();
        let target = folder.join(format!("snapshot-bench-{}.ntfs", std::process::id()));
        assert!(!target.exists());
        let start = Instant::now();
        let snapshots = load_snapshots(&source).unwrap();
        let load_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        save_snapshots(&target, &snapshots).unwrap();
        let save_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            std::fs::metadata(&target).unwrap().len(),
            std::fs::metadata(&source).unwrap().len()
        );
        let mut index = Index::default();
        let start = Instant::now();
        for snapshot in &snapshots {
            win::append_index(
                &mut index,
                snapshot,
                &[format!("{}:", snapshot.drive as char).to_lowercase()],
            )
            .unwrap();
        }
        index.compact();
        let build_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "{}",
            serde_json::json!({"snapshot_load_ms":load_ms,"snapshot_save_ms":save_ms,
                "nodes":snapshots.iter().map(|s| s.nodes.len()).sum::<usize>(),
                "build_ms":build_ms,"entries":index.len(),"index_allocated_bytes":index.allocated_bytes()})
        );
        std::fs::remove_file(&target).unwrap();
    }
    fn record() -> Vec<u8> {
        let mut b = vec![0; 1024];
        b[..4].copy_from_slice(b"FILE");
        b[4..6].copy_from_slice(&48_u16.to_le_bytes());
        b[6..8].copy_from_slice(&3_u16.to_le_bytes());
        b[16..18].copy_from_slice(&7_u16.to_le_bytes());
        b[20..22].copy_from_slice(&56_u16.to_le_bytes());
        b[22..24].copy_from_slice(&1_u16.to_le_bytes());
        b[24..28].copy_from_slice(&64_u32.to_le_bytes());
        b[28..32].copy_from_slice(&1024_u32.to_le_bytes());
        b[48..50].copy_from_slice(&0xabcd_u16.to_le_bytes());
        b[50..52].copy_from_slice(&0x1234_u16.to_le_bytes());
        b[52..54].copy_from_slice(&0x5678_u16.to_le_bytes());
        b[56..60].copy_from_slice(&u32::MAX.to_le_bytes());
        b[510..512].copy_from_slice(&0xabcd_u16.to_le_bytes());
        b[1022..1024].copy_from_slice(&0xabcd_u16.to_le_bytes());
        b
    }
    #[test]
    fn fixups_restore_trailers_and_reject_torn_records() {
        let mut b = record();
        fixup(&mut b).unwrap();
        assert_eq!(u16_at(&b, 510), Some(0x1234));
        assert_eq!(u16_at(&b, 1022), Some(0x5678));
        let mut torn = record();
        torn[1022] = 0;
        assert!(fixup(&mut torn).is_err());
    }
    #[test]
    fn ioctl_restored_first_word_equal_to_tag_is_not_a_torn_record() {
        let mut restored = record();
        restored[50..52].copy_from_slice(&0xabcd_u16.to_le_bytes());
        fixup(&mut restored).unwrap();
        assert_eq!(u16_at(&restored, 510), Some(0xabcd));
        assert_eq!(u16_at(&restored, 1022), Some(0x5678));
        normalize_ioctl_record(&mut restored).unwrap();
        let mut raw = record();
        normalize_ioctl_record(&mut raw).unwrap();
        assert_eq!(u16_at(&raw, 510), Some(0x1234));
        // Cached logical data can also differ from both the tag and the stale
        // saved word. Its header/attributes remain valid and must be accepted.
        restored[510..512].copy_from_slice(&0x9999_u16.to_le_bytes());
        restored[1022..1024].copy_from_slice(&0x8888_u16.to_le_bytes());
        normalize_ioctl_record(&mut restored).unwrap();
        let mut invalid = record();
        invalid[1022..1024].copy_from_slice(&0x9876_u16.to_le_bytes());
        invalid[24..28].copy_from_slice(&2048_u32.to_le_bytes());
        assert!(normalize_ioctl_record(&mut invalid).is_err());
    }
    #[test]
    fn runlist_sign_extension_and_fragment_offsets() {
        let mut a = vec![0; 80];
        a[8] = 1;
        a[32..34].copy_from_slice(&64_u16.to_le_bytes());
        a[64..71].copy_from_slice(&[0x11, 8, 100, 0x11, 4, 0xfc, 0]);
        let runs = parse_runs(&a).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[0].vcn, runs[0].lcn, runs[0].clusters), (0, 100, 8));
        assert_eq!((runs[1].vcn, runs[1].lcn, runs[1].clusters), (8, 96, 4));
    }
    #[test]
    fn rejects_bad_attribute_lengths_without_panicking() {
        let mut b = record();
        fixup(&mut b).unwrap();
        b[56..60].copy_from_slice(&0x30_u32.to_le_bytes());
        b[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_record(&b, 42).is_err());
    }
    #[test]
    fn parser_reads_korean_name_and_real_file_metadata() {
        fn resident_attr(kind: u32, value: &[u8]) -> Vec<u8> {
            let size = (24 + value.len() + 7) & !7;
            let mut b = vec![0; size];
            b[..4].copy_from_slice(&kind.to_le_bytes());
            b[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            b[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
            b[20..22].copy_from_slice(&24_u16.to_le_bytes());
            b[24..24 + value.len()].copy_from_slice(value);
            b
        }
        let mut b = record();
        let ticks = (1_700_000_000_u64 + 11_644_473_600) * 10_000_000;
        let mut standard = vec![0; 72];
        standard[..8].copy_from_slice(&ticks.to_le_bytes());
        standard[8..16].copy_from_slice(&(ticks + 30 * 10_000_000).to_le_bytes());
        let name: Vec<u16> = "보고서_2026.pdf".encode_utf16().collect();
        let mut filename = vec![0; 66 + name.len() * 2];
        filename[..8].copy_from_slice(&(5_u64 | (1 << 48)).to_le_bytes());
        filename[64] = name.len() as u8;
        filename[65] = 1;
        for (i, c) in name.iter().enumerate() {
            filename[66 + i * 2..68 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
        let mut offset = 56;
        for a in [
            resident_attr(0x10, &standard),
            resident_attr(0x30, &filename),
            resident_attr(0x80, b"hello"),
        ] {
            b[offset..offset + a.len()].copy_from_slice(&a);
            offset += a.len();
        }
        b[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        b[24..28].copy_from_slice(&((offset + 8) as u32).to_le_bytes());
        fixup(&mut b).unwrap();
        let parsed = parse_record(&b, 42).unwrap().unwrap();
        assert_eq!(parsed.frn, 42 | (7 << 48));
        assert_eq!(parsed.names[0].name, "보고서_2026.pdf");
        assert_eq!(parsed.size, Some(5));
        assert_eq!(parsed.created, Some(1_700_000_000));
        assert_eq!(parsed.modified, Some(1_700_000_030));
    }
    #[test]
    fn extension_only_names_and_later_data_segments_are_not_lost() {
        use std::collections::HashMap;
        let seq = 1_u64 << 48;
        let mut s = Snapshot::default();
        s.add(&Parsed {
            frn: 100 | seq,
            names: vec![FileName {
                parent: 5 | seq,
                namespace: 1,
                name: "base.txt".into(),
            }],
            ..Parsed::default()
        })
        .unwrap();
        let mut bases = HashMap::new();
        bases.insert(
            200 | seq,
            Parsed {
                frn: 200 | seq,
                is_dir: true,
                created: Some(1000),
                modified: Some(2000),
                ..Parsed::default()
            },
        );
        bases.insert(
            300 | seq,
            Parsed {
                frn: 300 | seq,
                created: Some(3000),
                modified: Some(4000),
                ..Parsed::default()
            },
        );
        bases.insert(
            400 | seq,
            Parsed {
                frn: 400 | seq,
                size: Some(7),
                names: vec![FileName {
                    parent: 5 | seq,
                    namespace: 2,
                    name: "DOSONLY.TXT".into(),
                }],
                ..Parsed::default()
            },
        );
        merge_extensions(
            &mut s,
            bases,
            vec![
                Parsed {
                    frn: 501 | seq,
                    base: 100 | seq,
                    names: vec![FileName {
                        parent: 5 | seq,
                        namespace: 1,
                        name: "alias.txt".into(),
                    }],
                    ..Parsed::default()
                },
                Parsed {
                    frn: 502 | seq,
                    base: 200 | seq,
                    names: vec![FileName {
                        parent: 5 | seq,
                        namespace: 1,
                        name: "확장 폴더".into(),
                    }],
                    ..Parsed::default()
                },
                Parsed {
                    frn: 503 | seq,
                    base: 300 | seq,
                    names: vec![FileName {
                        parent: 200 | seq,
                        namespace: 1,
                        name: "확장 파일.txt".into(),
                    }],
                    ..Parsed::default()
                },
                Parsed {
                    frn: 504 | seq,
                    base: 100 | seq,
                    size: Some(99),
                    ..Parsed::default()
                },
                Parsed {
                    frn: 505 | seq,
                    base: 300 | seq,
                    size: Some(123),
                    ..Parsed::default()
                },
            ],
        )
        .unwrap();
        assert_eq!(s.nodes.len(), 5);
        let dir = s.nodes.iter().find(|n| n.frn == 200 | seq).unwrap();
        assert_ne!(dir.flags & NODE_DIRECTORY, 0);
        assert_eq!(s.name(dir), "확장 폴더");
        assert_eq!(dir.modified, 2000);
        assert!(
            s.nodes
                .iter()
                .filter(|n| n.frn == 100 | seq)
                .all(|n| n.size == 99)
        );
        let file = s.nodes.iter().find(|n| n.frn == 300 | seq).unwrap();
        assert_eq!(s.name(file), "확장 파일.txt");
        assert_eq!(file.size, 123);
        assert_eq!(file.created, 3000);
        assert!(s.nodes.iter().any(|n| s.name(n) == "DOSONLY.TXT"));
    }
    #[test]
    fn replay_refreshes_old_new_and_deleted_child_parents() {
        use std::collections::HashSet;
        let seq = 1_u64 << 48;
        let mut snapshot = Snapshot::default();
        snapshot
            .add(&Parsed {
                frn: 100 | seq,
                names: vec![FileName {
                    parent: 10 | seq,
                    namespace: 1,
                    name: "renamed.txt".into(),
                }],
                ..Parsed::default()
            })
            .unwrap();
        snapshot
            .add(&Parsed {
                frn: 200 | seq,
                names: vec![FileName {
                    parent: 30 | seq,
                    namespace: 1,
                    name: "deleted.txt".into(),
                }],
                ..Parsed::default()
            })
            .unwrap();
        let refreshed = vec![Parsed {
            frn: 100 | seq,
            names: vec![FileName {
                parent: 20 | seq,
                namespace: 1,
                name: "moved.txt".into(),
            }],
            ..Parsed::default()
        }];
        let parents = affected_parent_references(&snapshot, &HashSet::from([100, 200]), &refreshed);
        assert_eq!(parents, HashSet::from([10 | seq, 20 | seq, 30 | seq]));
    }
    #[test]
    fn sidecar_roundtrip_and_bounded_corruption() {
        let p = std::env::temp_dir().join(format!(
            "qf-mft-sidecar-{}-{}.bin",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut s = Snapshot {
            drive: b'C',
            serial: 123,
            journal_id: 42,
            next_usn: 100,
            ..Snapshot::default()
        };
        s.add(&Parsed {
            frn: 123,
            names: vec![FileName {
                parent: 5,
                namespace: 1,
                name: "보고서.txt".into(),
            }],
            size: Some(42),
            ..Parsed::default()
        })
        .unwrap();
        save_snapshots(&p, &[s]).unwrap();
        let loaded = load_snapshots(&p).unwrap();
        assert_eq!(loaded[0].name(&loaded[0].nodes[0]), "보고서.txt");
        assert_eq!(loaded[0].nodes[0].size, 42);
        let mut bytes = std::fs::read(&p).unwrap();
        bytes.truncate(bytes.len() - 1);
        std::fs::write(&p, bytes).unwrap();
        assert!(load_snapshots(&p).is_err());
        std::fs::remove_file(p).unwrap();
    }
}
