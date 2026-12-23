//! Compact 24-byte file records, deduplicated names, and shared folder trees.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    hash::{Hash, Hasher},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub parent: u32,
    pub size: Option<u64>,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub is_dir: bool,
}
#[derive(Clone, Copy, Debug)]
pub struct EntryView<'a> {
    pub name: &'a str,
    pub parent: u32,
    pub size: Option<u64>,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub is_dir: bool,
}
impl EntryView<'_> {
    pub fn to_owned(self) -> Entry {
        Entry {
            name: self.name.to_owned(),
            parent: self.parent,
            size: self.size,
            created: self.created,
            modified: self.modified,
            is_dir: self.is_dir,
        }
    }
}
// Splitting size into u32 words avoids u64 alignment padding.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub(crate) struct Record(pub(crate) [u32; 6]);
// QFI still stores seven words per row. The two flag bits share the
// in-memory parent word (the format permits at most 2 million folders).
impl Record {
    const MASK: u32 = (1 << 30) - 1;
    pub(crate) fn parent(&self) -> u32 {
        self.0[1] & Self::MASK
    }
    pub(crate) fn is_dir(&self) -> bool {
        self.0[1] & (1 << 30) != 0
    }
    fn pack(parent: u32, flags: u32) -> u32 {
        if parent > Self::MASK || flags > 3 {
            u32::MAX
        } else {
            parent | (flags << 30)
        }
    }
    pub(crate) fn from_disk([name, parent, lo, hi, created, modified, flags]: [u32; 7]) -> Self {
        // A malformed parent/flag produces a parent rejected by validation.
        Self([name, Self::pack(parent, flags), lo, hi, created, modified])
    }
    pub(crate) fn disk(&self) -> [u32; 7] {
        let [name, word, lo, hi, created, modified] = self.0;
        [name, self.parent(), lo, hi, created, modified, word >> 30]
    }
}
const NO_TIME: u32 = u32::MAX;
const WIDE_TIME: u32 = u32::MAX - 1;
const NO_NODE: u32 = u32::MAX;
pub(crate) const NAME_BLOCK_BYTES: usize = 16 * 1024;

/// Row IDs grouped by their original parent on an immutable snapshot. Prefix
/// offsets keep the storage at one u32 per row and one per folder.
#[derive(Clone, Debug)]
struct FolderRows {
    starts: Vec<u32>,
    rows: Vec<u32>,
}
impl FolderRows {
    fn new(records: &[Record], folders: usize) -> Self {
        let mut starts = vec![0u32; folders + 1];
        for record in records {
            if let Some(count) = starts[..folders].get_mut(record.parent() as usize) {
                *count += 1;
            }
        }
        let mut total = 0;
        for offset in &mut starts {
            total += *offset;
            *offset = total;
        }
        let mut rows = vec![0; total as usize];
        // Fill backwards so each end offset becomes a start offset in place.
        for (row, record) in records.iter().enumerate().rev() {
            if let Some(offset) = starts[..folders].get_mut(record.parent() as usize) {
                *offset -= 1;
                rows[*offset as usize] = row as u32;
            }
        }
        Self { starts, rows }
    }
    fn get(&self, parent: u32) -> &[u32] {
        let i = parent as usize;
        match self.starts.get(i..i + 2) {
            Some([start, end]) => &self.rows[*start as usize..*end as usize],
            _ => &[], // Folder added after this immutable base was built.
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct EntryStore {
    pub(crate) records: Vec<Record>,
    pub(crate) names: Vec<u8>,
    pub(crate) wide_times: Vec<(u32, i64)>,
    intern: Option<HashMap<u64, u32>>,
    garbage_hint: usize,
    base: Option<Arc<EntryStore>>,
    patches: BTreeMap<usize, Entry>,
    shared_len: usize,
    folder_rows: OnceLock<(u32, Vec<u32>)>,
    rows_by_folder: OnceLock<FolderRows>,
    pub(crate) name_blocks: OnceLock<Vec<usize>>,
    pub(crate) korean_rows: OnceLock<Box<[u32]>>,
    pub(crate) names_have_separators: OnceLock<bool>,
}
impl EntryStore {
    /// Compact records for dense scans and the sparse row replacements in this view.
    pub(crate) fn compact_base(&self) -> (&Self, Option<&BTreeMap<usize, Entry>>) {
        (
            self.base.as_deref().unwrap_or(self),
            (!self.patches.is_empty()).then_some(&self.patches),
        )
    }
    /// Independent search blocks start on length prefixes, so matches can
    /// never be lost when different workers scan adjacent pieces of the pool.
    pub(crate) fn name_blocks(&self) -> &[usize] {
        self.name_blocks.get_or_init(|| {
            let mut blocks = vec![0];
            let mut offset = 0;
            let mut block_start = 0;
            while offset < self.names.len() {
                offset += 4 + self.name(offset as u32).len();
                if offset - block_start >= NAME_BLOCK_BYTES || offset == self.names.len() {
                    blocks.push(offset);
                    block_start = offset;
                }
            }
            blocks
        })
    }
    pub(crate) fn names_have_separators(&self) -> bool {
        *self.names_have_separators.get_or_init(|| {
            let mut offset = 0;
            while offset < self.names.len() {
                let name = self.name(offset as u32);
                if memchr::memchr2(b'/', b'\\', name.as_bytes()).is_some() {
                    return true;
                }
                offset += 4 + name.len();
            }
            false
        })
    }
    pub fn len(&self) -> usize {
        if self.base.is_some() {
            self.shared_len
        } else {
            self.records.len()
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, row: usize) -> Option<EntryView<'_>> {
        (row < self.len()).then(|| self.entry(row))
    }
    pub(crate) fn name_parent_kind(&self, row: usize) -> (&str, u32, bool) {
        if let Some(base) = &self.base {
            assert!(row < self.shared_len);
            if let Some(entry) = self.patches.get(&row) {
                return (&entry.name, entry.parent, entry.is_dir);
            }
            return base.name_parent_kind(row);
        }
        let record = &self.records[row];
        (self.name(record.0[0]), record.parent(), record.is_dir())
    }
    pub fn entry(&self, row: usize) -> EntryView<'_> {
        if let Some(base) = &self.base {
            assert!(row < self.shared_len);
            return self.patches.get(&row).map_or_else(
                || base.entry(row),
                |e| EntryView {
                    name: &e.name,
                    parent: e.parent,
                    size: e.size,
                    created: e.created,
                    modified: e.modified,
                    is_dir: e.is_dir,
                },
            );
        }
        let r = self.records[row].0;
        EntryView {
            name: self.name(r[0]),
            parent: self.records[row].parent(),
            size: (r[1] & (1 << 31) != 0).then_some(u64::from(r[2]) | (u64::from(r[3]) << 32)),
            created: self.time(row, false, r[4]),
            modified: self.time(row, true, r[5]),
            is_dir: self.records[row].is_dir(),
        }
    }
    fn time(&self, row: usize, modified: bool, value: u32) -> Option<i64> {
        match value {
            NO_TIME => None,
            WIDE_TIME => {
                let key = row as u32 * 2 + u32::from(modified);
                self.wide_times
                    .binary_search_by_key(&key, |&(k, _)| k)
                    .ok()
                    .map(|i| self.wide_times[i].1)
            }
            _ => Some(i64::from(value)),
        }
    }
    fn encode_time(&mut self, row: usize, modified: bool, value: Option<i64>) -> u32 {
        match value {
            None => NO_TIME,
            Some(t) if (0..i64::from(WIDE_TIME)).contains(&t) => t as u32,
            Some(t) => {
                self.wide_times
                    .push((row as u32 * 2 + u32::from(modified), t));
                WIDE_TIME
            }
        }
    }
    pub fn push(&mut self, entry: Entry) {
        self.push_view(EntryView {
            name: &entry.name,
            parent: entry.parent,
            size: entry.size,
            created: entry.created,
            modified: entry.modified,
            is_dir: entry.is_dir,
        });
    }
    pub fn push_view(&mut self, entry: EntryView<'_>) {
        if self.base.is_some() {
            self.patches.insert(self.shared_len, entry.to_owned());
            self.shared_len += 1;
            return;
        }
        let name = self.intern_name(entry.name);
        self.push_record(entry, name);
    }
    fn push_record(&mut self, entry: EntryView<'_>, name: u32) {
        self.korean_rows.take();
        let row = self.len();
        let created = self.encode_time(row, false, entry.created);
        let modified = self.encode_time(row, true, entry.modified);
        let size = entry.size.unwrap_or(0);
        self.records.push(Record::from_disk([
            name,
            entry.parent,
            size as u32,
            (size >> 32) as u32,
            created,
            modified,
            u32::from(entry.is_dir) | (u32::from(entry.size.is_some()) << 1),
        ]));
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = EntryView<'_>> + '_ {
        (0..self.len()).map(|row| self.entry(row))
    }
    /// File change batches usually affect only a few parents. Reuse the base
    /// lookup across publications and visit moved, appended or modified rows
    /// in the overlay separately.
    pub(crate) fn visit_folder_rows<T>(
        &self,
        folder_count: usize,
        affected: &HashMap<u32, T>,
        mut visit: impl FnMut(usize, EntryView<'_>, &T),
    ) {
        if affected.is_empty() {
            return;
        }
        let Some(base) = &self.base else {
            for (row, record) in self.records.iter().enumerate() {
                if let Some(values) = affected.get(&record.parent()) {
                    visit(row, self.entry(row), values);
                }
            }
            return;
        };
        let by_folder = base
            .rows_by_folder
            .get_or_init(|| FolderRows::new(&base.records, folder_count));
        for (&parent, values) in affected {
            for &id in by_folder.get(parent) {
                let row = id as usize;
                if row < self.shared_len && !self.patches.contains_key(&row) {
                    visit(row, base.entry(row), values);
                }
            }
        }
        for (&row, entry) in &self.patches {
            if let Some(values) = affected.get(&entry.parent) {
                visit(row, self.entry(row), values);
            }
        }
    }
    pub(crate) fn matching_rows_in_folders<T>(
        &self,
        folder_count: usize,
        affected: &HashMap<u32, T>,
        mut matches: impl FnMut(EntryView<'_>, &T) -> bool,
    ) -> Vec<usize> {
        let mut rows = Vec::new();
        self.visit_folder_rows(folder_count, affected, |row, entry, values| {
            if matches(entry, values) {
                rows.push(row);
            }
        });
        rows
    }
    pub(crate) fn retain_in_folders<T>(
        &mut self,
        folder_count: usize,
        affected: &HashMap<u32, T>,
        mut keep: impl FnMut(EntryView<'_>, &T) -> bool,
    ) {
        if affected.is_empty() {
            return;
        }
        if self.base.is_none() {
            self.retain(|entry| affected.get(&entry.parent).is_none_or(|v| keep(entry, v)));
            return;
        }
        let mut removed = self.matching_rows_in_folders(folder_count, affected, |e, v| !keep(e, v));
        // Match retain's swap-with-tail order without inspecting other rows.
        removed.sort_unstable();
        let mut pending = removed.as_slice();
        while let Some((&row, rest)) = pending.split_first() {
            pending = rest;
            while pending.last() == Some(&(self.shared_len - 1)) {
                self.remove_shared_row(self.shared_len - 1);
                pending = &pending[..pending.len() - 1];
            }
            self.remove_shared_row(row);
        }
    }
    /// The watched folder is small relative to the volume. Cache only its
    /// original row IDs on the immutable base, and visit subsequent edits separately.
    pub(crate) fn retain_in_folder(
        &mut self,
        parent: u32,
        mut keep: impl FnMut(EntryView<'_>) -> bool,
    ) {
        let Some(base) = &self.base else {
            self.retain(|e| e.parent != parent || keep(e));
            return;
        };
        let (cached_parent, rows) = base.folder_rows.get_or_init(|| {
            (
                parent,
                base.records
                    .iter()
                    .enumerate()
                    .filter_map(|(row, r)| (r.parent() == parent).then_some(row as u32))
                    .collect(),
            )
        });
        if *cached_parent != parent {
            self.retain(|e| e.parent != parent || keep(e));
            return;
        }
        let mut removed = Vec::new();
        for &id in rows {
            let row = id as usize;
            if row < self.shared_len && !self.patches.contains_key(&row) && !keep(base.entry(row)) {
                removed.push(row);
            }
        }
        for (&row, entry) in &self.patches {
            if entry.parent == parent && !keep(self.entry(row)) {
                removed.push(row);
            }
        }
        removed.sort_unstable();
        for row in removed.into_iter().rev() {
            self.remove_shared_row(row);
        }
    }
    fn remove_shared_row(&mut self, row: usize) {
        let last = self.shared_len - 1;
        if row != last {
            let replacement = self.entry(last).to_owned();
            self.patches.insert(row, replacement);
        }
        self.patches.remove(&last);
        self.shared_len -= 1;
    }
    pub fn retain(&mut self, mut keep: impl FnMut(EntryView<'_>) -> bool) {
        if self.base.is_some() {
            // Dense row IDs are maintained by moving the last live row into a
            // deleted slot. Only changed rows are copied; old snapshots stay live.
            let mut row = 0;
            while row < self.shared_len {
                if keep(self.entry(row)) {
                    row += 1;
                    continue;
                }
                self.remove_shared_row(row);
            }
            return;
        }
        self.korean_rows.take();
        let mut to = 0;
        let mut wide = Vec::with_capacity(self.wide_times.len());
        for from in 0..self.len() {
            let view = self.entry(from);
            if keep(view) {
                if self.records[from].0[4] == WIDE_TIME {
                    wide.push((to as u32 * 2, view.created.unwrap()));
                }
                if self.records[from].0[5] == WIDE_TIME {
                    wide.push((to as u32 * 2 + 1, view.modified.unwrap()));
                }
                self.records[to] = self.records[from];
                to += 1;
            } else {
                self.garbage_hint = self.garbage_hint.saturating_add(view.name.len() + 4);
            }
        }
        self.records.truncate(to);
        self.wide_times = wide;
    }
    pub fn set_parent(&mut self, row: usize, parent: u32) {
        if self.base.is_some() {
            let mut entry = self.entry(row).to_owned();
            entry.parent = parent;
            self.patches.insert(row, entry);
            return;
        }
        let word = &mut self.records[row].0[1];
        *word = Record::pack(parent, *word >> 30);
    }
    pub fn compact(&mut self) {
        if self.base.is_some() {
            // Consolidate only after material churn, not on every publication.
            if self.patches.len() > 65_536 && self.patches.len() > self.len() / 8 {
                *self = self.iter().map(EntryView::to_owned).collect();
                self.compact();
            }
            return;
        }
        self.intern = None;
        if self.garbage_hint >= 8 * 1024 * 1024 && self.garbage_hint >= self.names.len() / 4 {
            self.reclaim_names();
        }
        self.records.shrink_to_fit();
        self.names.shrink_to_fit();
        self.wide_times.shrink_to_fit();
    }
    /// Repack only after material deletion churn. A bit mask and sorted offset
    /// remap keep this bounded; neither a second name pool nor a full hash table
    /// is needed while the existing index remains resident.
    fn reclaim_names(&mut self) {
        self.name_blocks.take();
        self.names_have_separators.take();
        self.garbage_hint = 0;
        let mut live = vec![0u64; self.names.len().div_ceil(64)];
        for record in &self.records {
            let offset = record.0[0] as usize;
            live[offset / 64] |= 1u64 << (offset % 64);
        }
        let (mut from, mut to) = (0usize, 0usize);
        let mut remap = Vec::<(u32, u32)>::new();
        while from < self.names.len() {
            let length =
                4 + u32::from_le_bytes(self.names[from..from + 4].try_into().unwrap()) as usize;
            if live[from / 64] & (1u64 << (from % 64)) != 0 {
                if from != to {
                    self.names.copy_within(from..from + length, to);
                    remap.push((from as u32, to as u32));
                }
                to += length;
            }
            from += length;
        }
        drop(live);
        for record in &mut self.records {
            if let Ok(position) = remap.binary_search_by_key(&record.0[0], |&(old, _)| old) {
                record.0[0] = remap[position].1;
            }
        }
        self.names.truncate(to);
    }
    pub fn allocated_bytes(&self) -> usize {
        if let Some(base) = &self.base {
            return base.allocated_bytes()
                + self
                    .patches
                    .values()
                    .map(|e| 96 + e.name.capacity())
                    .sum::<usize>();
        }
        self.records.capacity() * std::mem::size_of::<Record>()
            + self.korean_rows.get().map_or(0, |rows| rows.len() * 4)
            + self
                .name_blocks
                .get()
                .map_or(0, |blocks| std::mem::size_of_val(blocks.as_slice()))
            + self
                .folder_rows
                .get()
                .map_or(0, |(_, rows)| rows.capacity() * 4)
            + self.rows_by_folder.get().map_or(0, |lookup| {
                (lookup.rows.capacity() + lookup.starts.capacity()) * 4
            })
            + self.names.capacity()
            + self.wide_times.capacity() * 16
            + self.intern.as_ref().map_or(0, |m| m.capacity() * 24)
    }
    pub(crate) fn name(&self, offset: u32) -> &str {
        let start = offset as usize;
        let length = u32::from_le_bytes(self.names[start..start + 4].try_into().unwrap()) as usize;
        // Pools are populated from str or validated cache bytes only.
        unsafe { std::str::from_utf8_unchecked(&self.names[start + 4..start + 4 + length]) }
    }
    fn intern_name(&mut self, value: &str) -> u32 {
        self.name_blocks.take();
        self.names_have_separators.take();
        if self.intern.is_none() {
            if !self.names.is_empty() {
                // A compact/loaded index receives a few watcher updates at a
                // time. Rebuilding the all-filename hash table for each edit
                // would temporarily allocate tens of megabytes. Append those
                // small changes directly; deletion churn is reclaimed later.
                let offset = u32::try_from(self.names.len()).expect("name pool exceeds 4 GiB");
                self.names
                    .extend_from_slice(&(value.len() as u32).to_le_bytes());
                self.names.extend_from_slice(value.as_bytes());
                return offset;
            }
            self.intern = Some(HashMap::new());
        }
        let mut hash = hash_name(0, value);
        while let Some(&offset) = self.intern.as_ref().unwrap().get(&hash) {
            if self.name(offset) == value {
                return offset;
            }
            hash = hash.wrapping_add(1);
        }
        let offset = u32::try_from(self.names.len()).expect("name pool exceeds 4 GiB");
        self.names
            .extend_from_slice(&(value.len() as u32).to_le_bytes());
        self.names.extend_from_slice(value.as_bytes());
        self.intern.as_mut().unwrap().insert(hash, offset);
        offset
    }
    fn share(&mut self) {
        if self.base.is_none() && !self.is_empty() {
            self.compact();
            let previous = std::mem::take(self);
            self.shared_len = previous.len();
            self.base = Some(Arc::new(previous));
        }
    }
    /// Only names referenced by this snapshot enter the checkpoint. Packed
    /// prefixes are at least four bytes apart and thus have distinct slots.
    fn materialized(&self) -> Self {
        let (base, patches) = self.compact_base();
        let mut offsets = vec![u32::MAX; base.names.len().div_ceil(4)];
        let mut first = 0;
        let patches = patches.into_iter().flat_map(|p| p.keys()).copied();
        for end in patches.clone().chain(std::iter::once(self.len())) {
            for record in &base.records[first.min(base.len())..end.min(base.len())] {
                offsets[record.0[0] as usize / 4] = 0;
            }
            first = end + 1;
        }
        let mut flat = Self::default();
        let mut patch_names: HashMap<&str, Option<u32>> = HashMap::new();
        let mut patch_lengths = [false; 256];
        for row in patches.clone() {
            let name = self.entry(row).name;
            patch_names.insert(name, None);
            patch_lengths[name.len() % 256] = true;
        }
        // The existing dictionary already shares offsets across rows. Copy
        // each surviving byte range once and resolve names used by new rows.
        let mut old = 0;
        let mut run = 0;
        while old < base.names.len() {
            let name = base.name(old as u32);
            let end = old + 4 + name.len();
            if offsets[old / 4] == u32::MAX {
                flat.names.extend_from_slice(&base.names[run..old]);
                run = end;
            } else {
                let new = (flat.names.len() + old - run) as u32;
                offsets[old / 4] = new;
                if patch_lengths[name.len() % 256] {
                    if let Some(offset) = patch_names.get_mut(name) {
                        *offset = Some(new);
                    }
                }
            }
            old = end;
        }
        flat.names.extend_from_slice(&base.names[run..]);
        flat.records.reserve_exact(self.len());
        first = 0;
        for end in patches.chain(std::iter::once(self.len())) {
            if first < end {
                flat.records.extend_from_slice(&base.records[first..end]);
                for record in &mut flat.records[first..end] {
                    record.0[0] = offsets[record.0[0] as usize / 4];
                }
                let start_key = first as u32 * 2;
                let end_key = end as u32 * 2;
                let start = base.wide_times.partition_point(|&(key, _)| key < start_key);
                let stop = base.wide_times.partition_point(|&(key, _)| key < end_key);
                flat.wide_times
                    .extend_from_slice(&base.wide_times[start..stop]);
            }
            if end < self.len() {
                let entry = self.entry(end);
                let offset = patch_names
                    .get_mut(entry.name)
                    .unwrap()
                    .get_or_insert_with(|| flat.intern_name(entry.name));
                flat.push_record(entry, *offset);
            }
            first = end + 1;
        }
        flat.intern = None;
        flat
    }
}
impl FromIterator<Entry> for EntryStore {
    fn from_iter<T: IntoIterator<Item = Entry>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let mut store = Self::default();
        store.records.reserve(iter.size_hint().0);
        for entry in iter {
            store.push(entry);
        }
        store
    }
}
impl IntoIterator for EntryStore {
    type Item = Entry;
    type IntoIter = OwnedEntries;
    fn into_iter(self) -> Self::IntoIter {
        OwnedEntries {
            store: self,
            row: 0,
        }
    }
}
/// Short-lived dictionary for bulk MFT projection. An offset is enough:
/// compare against the authoritative name on every collision. Bound probes
/// even when many unrelated filenames land in the same bucket.
pub(crate) struct BulkWriter<'a> {
    store: &'a mut EntryStore,
    slots: Vec<u32>,
}
impl EntryStore {
    pub(crate) fn bulk_writer(&mut self, rows: usize, bytes: usize) -> BulkWriter<'_> {
        self.name_blocks.take();
        self.names_have_separators.take();
        self.korean_rows.take();
        self.intern = None;
        self.records.reserve_exact(rows);
        self.names.reserve_exact(bytes * 2 / 3);
        BulkWriter {
            store: self,
            slots: vec![u32::MAX; rows.next_power_of_two()],
        }
    }
}
impl BulkWriter<'_> {
    pub(crate) fn push(&mut self, e: EntryView<'_>) {
        let mut slot = hash_name(0, e.name) as usize & (self.slots.len() - 1);
        for _ in 0..16 {
            let offset = self.slots[slot];
            if offset == u32::MAX {
                break;
            }
            if self.store.name(offset) == e.name {
                self.store.push_record(e, offset);
                return;
            }
            slot = (slot + 1) & (self.slots.len() - 1);
        }
        let offset = u32::try_from(self.store.names.len()).expect("name pool exceeds 4 GiB");
        self.store
            .names
            .extend_from_slice(&(e.name.len() as u32).to_le_bytes());
        self.store.names.extend_from_slice(e.name.as_bytes());
        self.slots[slot] = offset;
        self.store.push_record(e, offset);
    }
}
pub struct OwnedEntries {
    store: EntryStore,
    row: usize,
}
impl Iterator for OwnedEntries {
    type Item = Entry;
    fn next(&mut self) -> Option<Entry> {
        let entry = self.store.get(self.row)?.to_owned();
        self.row += 1;
        Some(entry)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.store.len() - self.row;
        (n, Some(n))
    }
}
impl ExactSizeIterator for OwnedEntries {}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct FolderNode {
    pub(crate) parent: u32,
    pub(crate) offset: u32,
    pub(crate) len: u32,
}
#[derive(Clone, Copy, Debug)]
struct FolderLookup {
    low: u32,
    high: u32,
    id: u32,
}
impl FolderLookup {
    fn hash(self) -> u64 {
        u64::from(self.low) | (u64::from(self.high) << 32)
    }
}
#[derive(Clone, Debug, Default)]
pub struct FolderStore {
    pub(crate) ids: Vec<u32>,
    pub(crate) nodes: Vec<FolderNode>,
    pub(crate) names: Vec<u8>,
    intern: Option<HashMap<u64, u32>>,
    lookup: OnceLock<Vec<FolderLookup>>,
    base: Option<Arc<FolderStore>>,
}
impl FolderStore {
    // NTFS names have no embedded separators. Encode a separator with
    // the child component, so a single node serves as both folder and parent.
    pub(crate) fn append_ntfs_node(&mut self, parent: u32, separator: bool, name: &str) -> u32 {
        self.lookup.take();
        self.intern = None;
        let id = self.nodes.len() as u32;
        let offset = self.names.len() as u32;
        if separator {
            self.names.push(b'\\');
        }
        self.names.extend_from_slice(name.as_bytes());
        self.nodes.push(FolderNode {
            parent,
            offset,
            len: name.len() as u32 + u32::from(separator),
        });
        id
    }
    pub(crate) fn publish_ntfs_node(&mut self, node: u32) -> Result<u32, String> {
        let next = u32::try_from(self.len()).map_err(|_| "NTFS 폴더 수가 너무 많습니다.")?;
        self.ids.push(node);
        Ok(next)
    }

    pub fn len(&self) -> usize {
        self.base.as_ref().map_or(0, |b| b.len()) + self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Adds exactly one public folder ID, even when ancestors need new nodes.
    pub fn push(&mut self, value: String) {
        self.intern_path(&value);
    }
    pub fn intern_path(&mut self, value: &str) -> u32 {
        self.lookup.take();
        if self.intern.is_none() {
            let mut intern = HashMap::with_capacity(self.nodes.len());
            for (id, node) in self.nodes.iter().enumerate() {
                let mut hash = hash_name(node.parent, self.node_name(*node));
                while intern.contains_key(&hash) {
                    hash = hash.wrapping_add(1);
                }
                intern.insert(hash, id as u32);
            }
            self.intern = Some(intern);
        }
        // Pieces include original separators, preserving UNC and trailing roots.
        let mut parent = NO_NODE;
        let mut start = 0;
        for (offset, c) in value.char_indices() {
            if c == '\\' || c == '/' {
                parent = self.intern_node(parent, &value[start..offset + c.len_utf8()]);
                start = offset + c.len_utf8();
            }
        }
        if start < value.len() {
            parent = self.intern_node(parent, &value[start..]);
        }
        if parent == NO_NODE {
            parent = self.intern_node(parent, value);
        }
        let id = self.len() as u32;
        self.ids.push(parent);
        id
    }
    fn intern_node(&mut self, parent: u32, value: &str) -> u32 {
        let mut hash = hash_name(parent, value);
        while let Some(&id) = self.intern.as_ref().unwrap().get(&hash) {
            let node = self.nodes[id as usize];
            if node.parent == parent && self.node_name(node) == value {
                return id;
            }
            hash = hash.wrapping_add(1);
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(FolderNode {
            parent,
            offset: self.names.len() as u32,
            len: value.len() as u32,
        });
        self.names.extend_from_slice(value.as_bytes());
        self.intern.as_mut().unwrap().insert(hash, id);
        id
    }
    fn node_name(&self, node: FolderNode) -> &str {
        let start = node.offset as usize;
        unsafe { std::str::from_utf8_unchecked(&self.names[start..start + node.len as usize]) }
    }
    pub fn path(&self, folder: usize) -> String {
        let base_len = self.base.as_ref().map_or(0, |b| b.len());
        if folder < base_len {
            return self.base.as_ref().unwrap().path(folder);
        }
        let folder = folder - base_len;
        let mut node = self.ids[folder];
        let mut pieces = Vec::with_capacity(16);
        let mut length = 0;
        while node != NO_NODE {
            let n = self.nodes[node as usize];
            let part = self.node_name(n);
            length += part.len();
            pieces.push(part);
            node = n.parent;
        }
        let mut path = String::with_capacity(length);
        for part in pieces.into_iter().rev() {
            path.push_str(part);
        }
        path
    }
    /// Reuse both buffers while searching many files. No complete folder-path
    /// string table is retained alongside the compact tree.
    pub(crate) fn write_path(&self, folder: usize, path: &mut String, ancestry: &mut Vec<u32>) {
        let base_len = self.base.as_ref().map_or(0, |b| b.len());
        if folder < base_len {
            self.base
                .as_ref()
                .unwrap()
                .write_path(folder, path, ancestry);
            return;
        }
        let folder = folder - base_len;
        path.clear();
        ancestry.clear();
        let mut node = self.ids[folder];
        while node != NO_NODE {
            ancestry.push(node);
            node = self.nodes[node as usize].parent;
        }
        for &node in ancestry.iter().rev() {
            path.push_str(self.node_name(self.nodes[node as usize]));
        }
    }
    pub fn get(&self, folder: usize) -> Option<String> {
        (folder < self.len()).then(|| self.path(folder))
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = String> + '_ {
        (0..self.len()).map(|id| self.path(id))
    }
    /// Lazy twelve-byte-per-folder lookup. Construct paths one at a time so an
    /// ordinary file edit never needs a full map of allocated path strings.
    /// Hash collisions are verified against the original path before returning.
    pub fn find_path(&self, path: &str) -> Option<u32> {
        use rayon::prelude::*;
        if let Some(base) = &self.base {
            if let Some(id) = base.find_path(path) {
                return Some(id);
            }
        }
        let normalized = normalized_folder(path);
        let hash = hash_name(1, &normalized);
        let lookup = self.lookup.get_or_init(|| {
            let first = self.base.as_ref().map_or(0, |b| b.len());
            let key = |(path, ancestry): &mut (String, Vec<u32>), id| {
                self.write_path(id, path, ancestry);
                let hash = if path.is_ascii() && !path.contains('/') {
                    path.make_ascii_lowercase();
                    hash_name(1, path.trim_end_matches('\\'))
                } else {
                    hash_name(1, &normalized_folder(path))
                };
                FolderLookup {
                    low: hash as u32,
                    high: (hash >> 32) as u32,
                    id: id as u32,
                }
            };
            let sort_key = |row: &FolderLookup| (row.hash(), row.id);
            let ids = first..self.len();
            let mut lookup: Vec<_>;
            if ids.len() >= 16_384 {
                lookup = ids
                    .into_par_iter()
                    .with_min_len(1024)
                    .map_init(|| (String::new(), Vec::new()), key)
                    .collect();
                lookup.par_sort_unstable_by_key(sort_key);
            } else {
                let mut scratch = (String::new(), Vec::new());
                lookup = ids.map(|id| key(&mut scratch, id)).collect();
                lookup.sort_unstable_by_key(sort_key);
            }
            lookup
        });
        let start = lookup.partition_point(|key| key.hash() < hash);
        lookup[start..]
            .iter()
            .take_while(|key| key.hash() == hash)
            .find(|key| normalized_folder(&self.path(key.id as usize)) == normalized)
            .map(|key| key.id)
    }
    pub fn compact(&mut self) {
        self.intern = None;
        self.ids.shrink_to_fit();
        self.nodes.shrink_to_fit();
        self.names.shrink_to_fit();
    }
    pub fn allocated_bytes(&self) -> usize {
        self.base.as_ref().map_or(0, |b| b.allocated_bytes())
            + self.ids.capacity() * 4
            + self.nodes.capacity() * 12
            + self.names.capacity()
            + self.intern.as_ref().map_or(0, |m| m.capacity() * 24)
            + self.lookup.get().map_or(0, |lookup| lookup.capacity() * 12)
    }
    fn share(&mut self) {
        if self.base.is_none() && !self.is_empty() {
            self.compact();
            self.base = Some(Arc::new(std::mem::take(self)));
        }
    }
    fn materialized(&self) -> Self {
        let first = self.base.as_deref().unwrap_or(self);
        let mut flat = Self::default();
        flat.ids.clone_from(&first.ids);
        flat.nodes.clone_from(&first.nodes);
        flat.names.clone_from(&first.names);
        // Overlay nodes form their own tree. Re-intern only the added paths
        // so their common ancestors can reuse nodes from the checkpoint.
        for id in first.ids.len()..self.len() {
            flat.intern_path(&self.path(id));
        }
        flat.intern = None;
        flat
    }
}
impl FromIterator<String> for FolderStore {
    fn from_iter<T: IntoIterator<Item = String>>(iter: T) -> Self {
        let mut folders = Self::default();
        for folder in iter {
            folders.push(folder);
        }
        folders
    }
}
impl From<Vec<String>> for FolderStore {
    fn from(value: Vec<String>) -> Self {
        value.into_iter().collect()
    }
}
fn normalized_folder(path: &str) -> String {
    let path = path.trim_end_matches(['\\', '/']);
    if path.contains('/') {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_lowercase()
    }
}
fn hash_name(parent: u32, value: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parent.hash(&mut hasher);
    value.hash(&mut hasher);
    hasher.finish()
}
#[derive(Clone, Debug, Default)]
pub struct Index {
    pub entries: EntryStore,
    pub folders: FolderStore,
    pub roots: Vec<String>,
    pub excluded_folders: Vec<String>,
    pub scan_ms: u64,
    pub skipped: u64,
    pub built_at: i64,
}
impl Index {
    /// Only rows patched in either view (or newly visible at the tail) can
    /// differ when both snapshots still use the same immutable records and paths.
    pub(crate) fn changed_rows_since(&self, previous: &Self) -> Option<Vec<u32>> {
        // New folder IDs are appended, never assigned to an unchanged row
        // in the immutable base. Rows using them are in the patch sets below.
        let same_folders =
            Arc::ptr_eq(self.folders.base.as_ref()?, previous.folders.base.as_ref()?);
        if !same_folders
            || !Arc::ptr_eq(self.entries.base.as_ref()?, previous.entries.base.as_ref()?)
        {
            return None;
        }
        let tail = self.len().saturating_sub(previous.len());
        let upper_bound = self.entries.patches.len() + previous.entries.patches.len() + tail;
        if upper_bound > 8192 {
            return None;
        }
        let mut rows: Vec<_> = self
            .entries
            .patches
            .keys()
            .chain(previous.entries.patches.keys())
            .copied()
            .filter(|&row| row < self.len())
            .chain(previous.len()..self.len())
            .map(|row| row as u32)
            .collect();
        rows.sort_unstable();
        rows.dedup();
        Some(rows)
    }
    pub fn share(&mut self) {
        self.entries.share();
        self.folders.share();
    }
    pub(crate) fn is_shared(&self) -> bool {
        self.entries.base.is_some() || self.folders.base.is_some()
    }
    pub(crate) fn materialized(&self) -> Self {
        Self {
            entries: self.entries.materialized(),
            folders: self.folders.materialized(),
            roots: self.roots.clone(),
            excluded_folders: self.excluded_folders.clone(),
            scan_ms: self.scan_ms,
            skipped: self.skipped,
            built_at: self.built_at,
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn entry(&self, row: usize) -> EntryView<'_> {
        self.entries.entry(row)
    }
    pub fn from_parts(entries: Vec<Entry>, folders: Vec<String>) -> Self {
        let mut result = Self {
            entries: entries.into_iter().collect(),
            folders: folders.into(),
            ..Self::default()
        };
        result.compact();
        result
    }
    pub fn compact(&mut self) {
        self.entries.compact();
        self.folders.compact();
    }
    pub fn allocated_bytes(&self) -> usize {
        self.entries.allocated_bytes() + self.folders.allocated_bytes()
    }
    pub fn full_path(&self, row: usize) -> String {
        let e = self.entry(row);
        let mut path = self.folders.path(e.parent as usize);
        if !path.ends_with(['\\', '/']) {
            path.push('\\');
        }
        path.push_str(e.name);
        path
    }
    pub fn parent_path(&self, row: usize) -> String {
        self.folders.path(self.entry(row).parent as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folder_removals_match_full_retain_across_patched_and_appended_rows() {
        let entry = |id: u32, parent| Entry {
            name: format!("item-{id}"),
            parent,
            size: Some(u64::from(id)),
            created: None,
            modified: None,
            is_dir: false,
        };
        let mut entries: EntryStore = (0..7).map(|id| entry(id, id % 2)).collect();
        entries.share();
        entries.set_parent(2, 2);
        entries.retain(|e| e.size != Some(1));
        entries.push(entry(7, 2));
        let affected = HashMap::from([(0, ()), (2, ())]);
        for mask in 0u32..256 {
            let keep = |e: EntryView<'_>| mask & (1 << e.size.unwrap()) == 0;
            let mut old = entries.clone();
            old.retain(|e| !affected.contains_key(&e.parent) || keep(e));
            let mut changed = entries.clone();
            changed.retain_in_folders(3, &affected, |e, ()| keep(e));
            assert_eq!(
                changed.iter().map(EntryView::to_owned).collect::<Vec<_>>(),
                old.iter().map(EntryView::to_owned).collect::<Vec<_>>(),
                "removal mask {mask}"
            );
        }
    }
    #[test]
    fn shared_snapshot_changes_copy_only_patches_and_preserve_old_rows() {
        let mut old = Index::default();
        old.folders.push("C:\\자료".into());
        for n in 0..100_000 {
            old.entries.push(Entry {
                name: format!("file-{n}"),
                parent: 0,
                size: Some(n),
                created: Some(-1),
                modified: Some(i64::MAX),
                is_dir: false,
            });
        }
        old.share();
        let mut updated = old.clone();
        assert!(Arc::ptr_eq(
            old.entries.base.as_ref().unwrap(),
            updated.entries.base.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(
            old.folders.base.as_ref().unwrap(),
            updated.folders.base.as_ref().unwrap()
        ));
        updated.entries.retain(|e| e.name != "file-17");
        updated.folders.push("C:\\다른 폴더".into());
        updated.entries.push(Entry {
            name: "새 파일".into(),
            parent: 1,
            size: Some(7),
            created: Some(-1),
            modified: Some(i64::MAX),
            is_dir: false,
        });
        assert_eq!(old.entries.entry(17).name, "file-17");
        assert_eq!(old.folders.len(), 1);
        assert_eq!(updated.entries.patches.len(), 2);
        assert_eq!(updated.entries.entry(17).name, "file-99999");
        assert_eq!(updated.full_path(99_999), "C:\\다른 폴더\\새 파일");
        assert_eq!(updated.folders.find_path("c:\\자료"), Some(0));
        assert_eq!(updated.folders.find_path("c:\\다른 폴더"), Some(1));
        let flat = updated.materialized();
        // Removed names must not survive in the persisted dictionary.
        assert!(
            !flat
                .entries
                .names
                .windows(11)
                .any(|w| w == b"\x07\0\0\0file-17")
        );
        for row in [0, 17, 99_999] {
            assert_eq!(flat.full_path(row), updated.full_path(row));
            assert_eq!(flat.entry(row).modified, Some(i64::MAX));
        }
        let path =
            std::env::temp_dir().join(format!("hyperfinder-shared-{}.bin", std::process::id()));
        crate::cache::save(&path, &updated).unwrap();
        let loaded = crate::cache::load(&path, &[]).unwrap();
        assert_eq!(loaded.full_path(99_999), updated.full_path(99_999));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn checkpoint_reuses_names_across_base_and_overlay_and_preserves_wide_times() {
        let mut index = Index::default();
        index.folders.push(r"C:\same".into());
        let original = Entry {
            name: "공통".into(),
            parent: 0,
            size: Some(17),
            created: Some(-9),
            modified: Some(i64::MAX),
            is_dir: false,
        };
        index.entries.push(original.clone());
        index.entries.push(Entry {
            name: "gone".into(),
            ..original.clone()
        });
        index.share();
        index.entries.retain(|e| e.name != "gone");
        for name in ["추가", "공통", "추가"] {
            index.entries.push(Entry {
                name: name.into(),
                ..original.clone()
            });
        }
        let flat = index.materialized();
        assert_eq!(flat.entries.names.len(), 8 + "공통추가".len());
        for row in 0..index.len() {
            assert_eq!(flat.entry(row).to_owned(), index.entry(row).to_owned());
        }
    }
    #[test]
    fn compact_records_are_24_bytes_and_lossless() {
        assert_eq!(std::mem::size_of::<Record>(), 24);
        let mut index = Index::default();
        index.folders.push("C:\\자료\\".into());
        for time in [None, Some(-1), Some(0), Some(4_294_967_294), Some(i64::MAX)] {
            index.entries.push(Entry {
                name: "동일.PDF".into(),
                parent: 0,
                size: Some(u64::MAX),
                created: time,
                modified: time,
                is_dir: false,
            });
        }
        index.compact();
        assert_eq!(index.entries.names.len(), 4 + "동일.PDF".len());
        assert_eq!(index.entry(1).created, Some(-1));
        assert_eq!(index.entry(4).modified, Some(i64::MAX));
        assert_eq!(index.entry(0).size, Some(u64::MAX));
        assert_eq!(index.full_path(0), "C:\\자료\\동일.PDF");
        index
            .entries
            .retain(|e| e.created.is_some_and(|t| t < 0 || t > 100));
        assert_eq!(index.entry(0).created, Some(-1));
        assert_eq!(index.entry(2).modified, Some(i64::MAX));
    }
    #[test]
    fn folders_share_ancestors_and_preserve_ids_and_spelling() {
        let paths = [
            "C:\\",
            "C:\\자료\\보고서",
            "C:\\자료\\사진",
            "\\\\server\\share\\x",
            "C:/mixed\\path/",
        ];
        let mut folders = FolderStore::default();
        for path in paths {
            folders.push(path.into());
        }
        folders.compact();
        assert_eq!(folders.iter().collect::<Vec<_>>(), paths);
        folders.push("C:\\자료\\보고서\\새폴더".into());
        assert_eq!(folders.path(5), "C:\\자료\\보고서\\새폴더");
    }
    #[test]
    fn lazy_folder_lookup_handles_windows_spelling_and_invalidation() {
        let mut folders = FolderStore::default();
        for path in ["C:\\", "C:\\자료\\Reports", "\\\\server\\Share\\한글"] {
            folders.push(path.into());
        }
        assert_eq!(folders.find_path("c:/자료/reports/"), Some(1));
        assert_eq!(folders.find_path("C:"), Some(0));
        assert_eq!(folders.find_path("\\\\SERVER\\share\\한글\\"), Some(2));
        assert_eq!(folders.find_path("C:\\자료\\missing"), None);
        assert_eq!(std::mem::size_of::<FolderLookup>(), 12);
        folders.push("C:\\자료\\New".into());
        folders.compact();
        assert_eq!(folders.find_path("c:\\자료\\new"), Some(3));
    }
    #[test]
    fn incremental_append_does_not_rebuild_all_filename_hashes() {
        let mut store = EntryStore::default();
        let entry = Entry {
            name: "old.txt".into(),
            parent: 0,
            size: None,
            created: None,
            modified: None,
            is_dir: false,
        };
        store.push(entry.clone());
        store.compact();
        store.push(Entry {
            name: "new.txt".into(),
            ..entry
        });
        assert!(store.intern.is_none());
        assert_eq!(store.entry(1).name, "new.txt");
    }
    #[test]
    fn name_reclamation_preserves_shared_names_and_wide_dates() {
        let mut store = EntryStore::default();
        for (name, created) in [
            ("discard", -1),
            ("shared", -2),
            ("discard2", -3),
            ("shared", -4),
            ("last", -5),
        ] {
            store.push(Entry {
                name: name.into(),
                parent: 0,
                size: None,
                created: Some(created),
                modified: None,
                is_dir: false,
            });
        }
        store.retain(|e| !e.name.starts_with("discard"));
        store.garbage_hint = usize::MAX;
        store.compact();
        assert_eq!(
            store.iter().map(|e| e.name).collect::<Vec<_>>(),
            ["shared", "shared", "last"]
        );
        assert_eq!(store.names.len(), 4 + "shared".len() + 4 + "last".len());
        assert_eq!(store.entry(1).created, Some(-4));
    }
}
