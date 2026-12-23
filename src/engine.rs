#[path = "interactive.rs"]
mod interactive;
#[path = "query.rs"]
pub(crate) mod query;
use crate::model::{EntryView, Index};
pub use interactive::RowOrder;
pub(crate) use interactive::{InteractiveSearch, SearchStop, WeakOrder};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    sync::{Arc, OnceLock, Weak},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchMode {
    Plain,
    Wildcard,
    Regex,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    All,
    Files,
    Folders,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortField {
    Name,
    Path,
    Size,
    Created,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchOptions {
    pub mode: SearchMode,
    pub match_path: bool,
    pub case_sensitive: bool,
    pub kind: EntryKind,
    pub sort: SortField,
    pub descending: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            mode: SearchMode::Plain,
            match_path: false,
            case_sensitive: false,
            kind: EntryKind::All,
            sort: SortField::Modified,
            descending: true,
        }
    }
}

pub struct SearchResult<R = Vec<u32>> {
    pub rows: R,
    pub elapsed_ms: f64,
    pub scanned_rows: usize,
}
// A pooled name hit can refer to millions of entries. Project it straight
// into row bits so a broad search never has to collect all the matching IDs
// just to turn them back into a bitset in the requested sort order.
enum Hits {
    Rows(Vec<u32>),
    Mask { words: Vec<u64>, len: usize },
}
impl Hits {
    fn len(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Mask { len, .. } => *len,
        }
    }
    fn into_rows(self, stop: SearchStop<'_>) -> Result<Vec<u32>, String> {
        match self {
            Self::Rows(rows) => Ok(rows),
            Self::Mask { words, len } => {
                let mut rows = Vec::with_capacity(len);
                for (i, mut word) in words.into_iter().enumerate() {
                    if i % 128 == 0 {
                        stop.check()?;
                    }
                    while word != 0 {
                        rows.push(i as u32 * 64 + word.trailing_zeros());
                        word &= word - 1;
                    }
                }
                Ok(rows)
            }
        }
    }
    fn into_mask(self, total: usize, stop: SearchStop<'_>) -> Result<Vec<u64>, String> {
        match self {
            Self::Mask { words, .. } => Ok(words),
            Self::Rows(rows) => {
                let mut words = vec![0; total.div_ceil(64)];
                for chunk in rows.chunks(8192) {
                    stop.check()?;
                    for &row in chunk {
                        words[row as usize / 64] |= 1 << (row % 64);
                    }
                }
                Ok(words)
            }
        }
    }
}

enum SearchOutput {
    Flat(SearchResult),
    Ranked {
        rows: RowOrder,
        known: usize,
        membership: Vec<u64>,
    },
}
const MAX_CANDIDATES: usize = 65_536;
struct PreviousSearch {
    engine: Weak<SearchEngine>,
    query: String,
    options: SearchOptions,
    rows: Vec<u32>,
}
/// One bounded candidate list, without keeping an old index alive during updates.
#[derive(Default)]
pub struct SearchSession {
    previous: Option<PreviousSearch>,
}
impl SearchSession {
    pub fn search(
        &mut self,
        engine: &Arc<SearchEngine>,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchResult, String> {
        let previous = self.previous.as_ref().filter(|previous| {
            Weak::ptr_eq(&previous.engine, &Arc::downgrade(engine))
                && same_predicate_options(&previous.options, options)
                && narrows_query(&previous.query, query, options.mode)
        });
        let ordered = previous.is_some_and(|p| {
            p.options.sort == options.sort && p.options.descending == options.descending
        });
        let result =
            engine.search_candidates(query, options, previous.map(|p| p.rows.as_slice()), ordered);
        self.previous = result
            .as_ref()
            .ok()
            .filter(|r| r.rows.len() <= MAX_CANDIDATES)
            .map(|r| PreviousSearch {
                engine: Arc::downgrade(engine),
                query: query.into(),
                options: options.clone(),
                rows: r.rows.clone(),
            });
        result
    }
}
fn same_predicate_options(a: &SearchOptions, b: &SearchOptions) -> bool {
    a.mode == b.mode
        && a.match_path == b.match_path
        && a.case_sensitive == b.case_sensitive
        && a.kind == b.kind
}
fn narrows_query(previous: &str, next: &str, mode: SearchMode) -> bool {
    if query::calendar(previous) || query::calendar(next) {
        return false;
    }
    if previous == next || previous.is_empty() {
        return true;
    }
    match mode {
        SearchMode::Plain => query::narrows(previous, next, mode),
        SearchMode::Wildcard if query::extended(previous, mode) || query::extended(next, mode) => {
            query::narrows(previous, next, mode)
        }
        SearchMode::Wildcard => {
            let contains_literal = |query: &str| {
                if query.starts_with('*') && query.ends_with('*') {
                    let middle = query.trim_matches('*');
                    (!middle.contains(['*', '?'])).then_some(middle.to_owned())
                } else {
                    None
                }
            };
            match (contains_literal(previous), contains_literal(next)) {
                (Some(a), Some(b)) => b.starts_with(&a),
                _ => false,
            }
        }
        SearchMode::Regex => false,
    }
}
struct SortedRows {
    field: SortField,
    ids: Arc<Vec<u32>>,
    known: usize,
}
// Fixed-width keys keep most comparisons inside the array being sorted.
// The original name, parent and row still decide every unresolved tie.
struct SortKey {
    primary: u64,
    prefix: u32,
    row: u32,
}
/// Keep the most recent column orders as compact row IDs.
pub struct SearchEngine {
    index: Arc<Index>,
    sorted: std::sync::Mutex<Vec<SortedRows>>,
    folder_ranks: OnceLock<Arc<Vec<u32>>>,
}
impl SearchEngine {
    pub fn new(mut index: Arc<Index>) -> Self {
        if let Some(unique) = Arc::get_mut(&mut index) {
            unique.compact();
            unique.share();
        }
        Self {
            index,
            sorted: std::sync::Mutex::new(Vec::new()),
            folder_ranks: OnceLock::new(),
        }
    }
    pub fn index(&self) -> &Arc<Index> {
        &self.index
    }
    pub fn into_index(self) -> Arc<Index> {
        self.index
    }
    pub fn search(&self, query: &str, options: &SearchOptions) -> Result<SearchResult, String> {
        self.search_candidates(query, options, None, false)
    }
    /// Update a completed result of this exact query and ordering. Its unchanged
    /// rows are already sorted, including tie breaks and missing metadata.
    #[cfg(test)]
    fn search_after_update(
        &self,
        previous: &Self,
        previous_rows: &[u32],
        query: &str,
        options: &SearchOptions,
    ) -> Result<Option<SearchResult>, String> {
        self.update_order(
            previous,
            previous_rows.iter(),
            previous_rows.len(),
            query,
            options,
            SearchStop::default(),
        )
        .map(|result| {
            result.map(|r| SearchResult {
                rows: r.rows.iter().copied().collect(),
                elapsed_ms: r.elapsed_ms,
                scanned_rows: r.scanned_rows,
            })
        })
    }
    pub(crate) fn update_order<'a>(
        &self,
        previous: &Self,
        previous_rows: impl Iterator<Item = &'a u32>,
        previous_len: usize,
        query: &str,
        options: &SearchOptions,
        stop: SearchStop<'_>,
    ) -> Result<Option<SearchResult<RowOrder>>, String> {
        stop.check()?;
        let started = Instant::now();
        // Relative dates can change even when no file does.
        if query::calendar(query) {
            return Ok(None);
        }
        let Some(changed) = self.index.changed_rows_since(&previous.index) else {
            return Ok(None);
        };
        // The two overlays can assign the same added ID to different paths.
        // Only reuse ranks when both folder tables are entirely shared.
        if self.index.folders.ids.is_empty()
            && previous.index.folders.ids.is_empty()
            && let Some(ranks) = previous.folder_ranks.get()
        {
            self.folder_ranks.get_or_init(|| ranks.clone());
        }
        let mut matches = self
            .search_candidates(query, options, Some(&changed), true)?
            .rows;
        let mut bits = vec![0u64; self.index.len().div_ceil(64)];
        for &row in &changed {
            bits[row as usize / 64] |= 1 << (row % 64);
        }
        let mut rows = Vec::with_capacity(previous_len + matches.len());
        for (i, &row) in previous_rows.enumerate() {
            if i % 8192 == 0 {
                stop.check()?;
            }
            if (row as usize) < self.index.len() && bits[row as usize / 64] & (1 << (row % 64)) == 0
            {
                rows.push(row);
            }
        }
        let compare = |a: u32, b: u32| {
            self.compare_sparse_rows(a as usize, b as usize, options.sort, options.descending)
        };
        matches.sort_unstable_by(|&a, &b| compare(a, b));
        // Insert whole runs from the back. Each untouched row moves at most
        // once and each changed row needs only a binary search for its place.
        let mut end = rows.len();
        rows.resize(end + matches.len(), 0);
        let mut out_end = rows.len();
        for row in matches.into_iter().rev() {
            let position = rows[..end].partition_point(|&old| compare(old, row).is_lt());
            let destination = out_end - (end - position);
            rows.copy_within(position..end, destination);
            rows[destination - 1] = row;
            end = position;
            out_end = destination - 1;
        }
        stop.check()?;
        // A full result becomes the new snapshot's canonical order. Keep the
        // UI and the sort cache on the same allocation across a publication.
        let rows = if rows.len() == self.index.len() && rows.len() >= 4096 {
            let mut cache = self.sorted.lock().unwrap_or_else(|e| e.into_inner());
            let field = options.sort;
            if let Some(order) = cache.iter().find(|s| s.field == field) {
                RowOrder::sorted(order, options.descending)
            } else {
                let known = match field {
                    SortField::Name | SortField::Path => rows.len(),
                    _ => rows.partition_point(|&row| known(self.index.entry(row as usize), field)),
                };
                if options.descending {
                    rows[..known].reverse();
                }
                let sorted = SortedRows {
                    field,
                    ids: Arc::new(rows),
                    known,
                };
                let view = RowOrder::sorted(&sorted, options.descending);
                self.reserve_order(&mut cache);
                cache.push(sorted);
                view
            }
        } else {
            RowOrder::from(rows)
        };
        Ok(Some(SearchResult {
            rows,
            scanned_rows: changed.len(),
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        }))
    }
    fn search_candidates(
        &self,
        query: &str,
        options: &SearchOptions,
        candidates: Option<&[u32]>,
        ordered: bool,
    ) -> Result<SearchResult, String> {
        match self.search_interruptible(
            query,
            options,
            candidates,
            ordered,
            None,
            SearchStop::default(),
            false,
        )? {
            SearchOutput::Flat(result) => Ok(result),
            SearchOutput::Ranked { .. } => unreachable!("flat search requested"),
        }
    }
    fn search_interruptible(
        &self,
        query: &str,
        options: &SearchOptions,
        candidates: Option<&[u32]>,
        ordered: bool,
        membership: Option<&[u64]>,
        stop: SearchStop<'_>,
        ranked: bool,
    ) -> Result<SearchOutput, String> {
        stop.check()?;
        let started = Instant::now();
        let expr = query::expression(query, options.mode, options.case_sensitive)?;
        let (base, patches) = self.index.entries.compact_base();
        let korean = !options.match_path
            && options.mode != SearchMode::Regex
            && expr
                .as_ref()
                .map_or_else(|| query::korean(query), |e| e.korean);
        // Include ALL patched rows: an ASCII base entry may now have a Korean
        // name, or a deletion may have moved the last row into its slot.
        let adjusted;
        let candidates = if candidates.is_none()
            && korean
            && let Some(rows) = base.korean_rows.get()
        {
            if let Some(patches) = patches {
                adjusted = rows
                    .iter()
                    .copied()
                    .filter(|&r| {
                        (r as usize) < self.index.len() && !patches.contains_key(&(r as usize))
                    })
                    .chain(patches.keys().map(|&r| r as u32))
                    .collect::<Vec<_>>();
                Some(adjusted.as_slice())
            } else {
                Some(&rows[..rows.partition_point(|&r| (r as usize) < self.index.len())])
            }
        } else {
            candidates
        };
        if let Some(expression) = expr {
            // An extension describes only the filename. For a broad query,
            // check each interned name once, then project to eligible files.
            if candidates.is_none()
                && !ordered
                && options.kind != EntryKind::Folders
                && let Some(ext) = expression.extension_only()
            {
                let opts = SearchOptions {
                    kind: EntryKind::Files,
                    match_path: false,
                    mode: SearchMode::Plain,
                    ..options.clone()
                };
                if let Some(hits) = self.search_name_pool("", &opts, ext, None, membership, stop) {
                    stop.check()?;
                    return self.order_hits(hits, options, self.index.len(), started, stop, ranked);
                }
            }
            // A positive literal restricts the name pool before the remaining
            // metadata and text predicates. Patched rows are verified directly.
            let probe = if !options.match_path && candidates.is_none() && base.len() >= 100_000 {
                expression.anchor.as_deref().and_then(|literal| {
                    matching_name_bits(base, literal, options.case_sensitive, None, stop)
                })
            } else {
                None
            };
            stop.check()?;
            let folders = if candidates.is_none()
                && membership.is_none()
                && probe.is_none()
                && self.index.len() >= self.index.folders.len().saturating_mul(2)
            {
                expression.folder_mask(&self.index, stop)
            } else {
                None
            };
            stop.check()?;
            let scan = |row: u32, scratch: &mut MatchScratch| {
                let i = row as usize;
                if stop.stopped() || membership.is_some_and(|m| m[i / 64] & (1 << (i % 64)) == 0) {
                    return false;
                }
                let verified = if let Some(bits) = &probe
                    && !patches.is_some_and(|p| p.contains_key(&i))
                {
                    let offset = base.records[i].0[0] as usize;
                    if bits.is_empty() || bits[offset / 256] & (1 << ((offset / 4) % 64)) == 0 {
                        return false;
                    }
                    true
                } else {
                    false
                };
                expression.matches(
                    &self.index,
                    self.index.entry(i),
                    options,
                    scratch,
                    verified,
                    folders.as_deref(),
                )
            };
            let scanned_rows = candidates.map_or(self.index.len(), <[u32]>::len);
            let hits = if let Some(ids) = candidates {
                if ids.len() < 2048 {
                    let mut scratch = MatchScratch::new(&Matcher::All);
                    Hits::Rows(
                        ids.iter()
                            .copied()
                            .filter(|&id| scan(id, &mut scratch))
                            .collect(),
                    )
                } else {
                    Hits::Rows(
                        ids.par_iter()
                            .with_min_len(512)
                            .map_init(
                                || MatchScratch::new(&Matcher::All),
                                |scratch, &id| scan(id, scratch).then_some(id),
                            )
                            .flatten_iter()
                            .collect(),
                    )
                }
            } else {
                let words: Vec<u64> = (0..self.index.len().div_ceil(64))
                    .into_par_iter()
                    .with_min_len(64)
                    .map_init(
                        || MatchScratch::new(&Matcher::All),
                        |scratch, word| {
                            let mut bits = 0u64;
                            if !stop.stopped() && membership.is_none_or(|m| m[word] != 0) {
                                for row in word * 64..self.index.len().min(word * 64 + 64) {
                                    bits |= (scan(row as u32, scratch) as u64) << (row % 64);
                                }
                            }
                            bits
                        },
                    )
                    .collect();
                let len = words.iter().map(|w| w.count_ones() as usize).sum();
                Hits::Mask { words, len }
            };
            stop.check()?;
            return if ordered {
                Ok(SearchOutput::Flat(SearchResult {
                    rows: hits.into_rows(stop)?,
                    scanned_rows,
                    elapsed_ms: started.elapsed().as_secs_f64() * 1000.,
                }))
            } else {
                self.order_hits(hits, options, scanned_rows, started, stop, ranked)
            };
        }
        // A glob wrapped in stars is a literal substring search, including
        // when the substring occurs in a shared parent directory. A leading
        // star plus a separator-free suffix can only end in the filename.
        let mut effective;
        let mut query = query;
        let mut options = options;
        if options.mode == SearchMode::Wildcard && query.starts_with('*') {
            let literal = query.trim_matches('*');
            if !literal.is_empty() && !literal.contains(['*', '?']) {
                if query.ends_with('*') {
                    effective = options.clone();
                    effective.mode = SearchMode::Plain;
                    options = &effective;
                    query = literal;
                } else if options.match_path && !literal.contains(['/', '\\']) {
                    effective = options.clone();
                    effective.match_path = false;
                    options = &effective;
                }
            }
        }
        let matcher = Matcher::new(query, options)?;
        let scanned_rows = candidates.map_or(self.index.len(), <[u32]>::len);
        if membership.is_none()
            && candidates.is_none()
            && matches!(matcher, Matcher::All)
            && options.kind == EntryKind::All
        {
            let mut cache = self.sorted.lock().unwrap_or_else(|p| p.into_inner());
            let sorted = self.sorted_rows(&mut cache, options.sort, stop)?;
            let mut rows = sorted.ids.as_ref().clone();
            if options.descending {
                rows[..sorted.known].reverse();
            }
            return Ok(SearchOutput::Flat(SearchResult {
                rows,
                scanned_rows,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            }));
        }
        let ending = WildcardEnding::new(query, options);
        let folders = &self.index.folders;
        let filename_literal = !query.contains(['/', '\\']);
        let terminal_separator = query
            .as_bytes()
            .last()
            .filter(|&&b| b == b'/' || b == b'\\');
        // A literal without a separator is wholly within the folder or name.
        // For mixed paths, the piece after the final separator is a necessary
        // filename substring when the complete match isn't in the folder.
        let mixed_path_tail = query
            .rsplit_once(['/', '\\'])
            .map(|(_, tail)| tail)
            .filter(|tail| tail.len() >= 3);
        let directory_matches = if options.match_path
            && options.mode == SearchMode::Plain
            && !query.is_empty()
            && (filename_literal || terminal_separator.is_some() || mixed_path_tail.is_some())
            && candidates.is_none()
            && scanned_rows >= 8192
            && folders.len() < scanned_rows / 2
        {
            let matches: Vec<bool> = (0..folders.len())
                .into_par_iter()
                .with_min_len(512)
                .map_init(
                    || MatchScratch::new(&matcher),
                    |scratch, parent| {
                        if stop.stopped() {
                            return false;
                        }
                        scratch.set_parent(&self.index, parent as u32);
                        scratch.matcher.matches(&scratch.path)
                    },
                )
                .collect();
            Some(matches)
        } else {
            None
        };
        stop.check()?;
        let eligible = |row: u32| {
            membership.is_none_or(|bits| bits[row as usize / 64] & (1 << (row % 64)) != 0)
        };
        let matches = |row: u32, scratch: &mut MatchScratch| {
            if !eligible(row) || stop.stopped() {
                return false;
            }
            let (name, parent, is_dir) = self.index.entries.name_parent_kind(row as usize);
            if (options.kind == EntryKind::Files && is_dir)
                || (options.kind == EntryKind::Folders && !is_dir)
            {
                return false;
            }
            if matches!(scratch.matcher, Matcher::All) {
                return true;
            }
            if let Some(decision) = ending.as_ref().and_then(|ending| ending.check(name)) {
                return decision;
            }
            if options.match_path {
                if let Some(matched) = &directory_matches {
                    if matched[parent as usize] {
                        return true;
                    }
                    if filename_literal {
                        return scratch.matcher.matches(name);
                    }
                    if terminal_separator.is_some_and(|sep| !name.as_bytes().contains(sep)) {
                        return false;
                    }
                }
                scratch.set_parent(&self.index, parent);
                scratch.path.push_str(name);
                scratch.matcher.matches(&scratch.path)
            } else {
                scratch.matcher.matches(name)
            }
        };
        let hits = if let Some(candidates) = candidates.filter(|rows| rows.len() >= 2048) {
            Hits::Rows(
                candidates
                    .par_chunks(512)
                    .flat_map_iter(|chunk| {
                        let mut scratch = MatchScratch::new(&matcher);
                        chunk
                            .iter()
                            .copied()
                            .filter(move |&row| matches(row, &mut scratch))
                    })
                    .collect(),
            )
        } else if let Some(candidates) = candidates {
            let mut scratch = MatchScratch::new(&matcher);
            Hits::Rows(
                candidates
                    .iter()
                    .copied()
                    .filter(|&row| matches(row, &mut scratch))
                    .collect(),
            )
        } else if let Some(rows) = self.search_name_pool(
            query,
            options,
            &matcher,
            directory_matches.as_deref(),
            membership,
            stop,
        ) {
            rows
        } else if self.index.len() >= 100_000 {
            Hits::Rows(
                (0..self.index.len() as u32)
                    .into_par_iter()
                    .with_min_len(8192)
                    .map_init(
                        || MatchScratch::new(&matcher),
                        |scratch, row| matches(row, scratch).then_some(row),
                    )
                    .filter_map(|row| row)
                    .collect(),
            )
        } else {
            let mut scratch = MatchScratch::new(&matcher);
            Hits::Rows(
                (0..self.index.len() as u32)
                    .filter(|&row| matches(row, &mut scratch))
                    .collect(),
            )
        };
        stop.check()?;
        if ordered {
            return Ok(SearchOutput::Flat(SearchResult {
                rows: hits.into_rows(stop)?,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                scanned_rows,
            }));
        }
        self.order_hits(hits, options, scanned_rows, started, stop, ranked)
    }
    fn order_hits(
        &self,
        hits: Hits,
        options: &SearchOptions,
        scanned_rows: usize,
        started: Instant,
        stop: SearchStop<'_>,
        ranked: bool,
    ) -> Result<SearchOutput, String> {
        let mut cache = self.sorted.lock().unwrap_or_else(|p| p.into_inner());
        let warm = cache.iter().any(|order| order.field == options.sort);
        // Building an order for millions of unrelated rows delays the first
        // filtered result. A previously built order is cheap to reuse.
        let count = hits.len();
        let use_cache =
            count > 0 && ((warm && count >= 4096) || count >= self.index.len().div_ceil(2));
        let mut rows;
        if !use_cache {
            rows = hits.into_rows(stop)?;
            self.sort_rows_checked(&mut rows, options.sort, options.descending, stop)?;
        } else {
            let sorted = self.sorted_rows(&mut cache, options.sort, stop)?;
            if count == self.index.len() && !ranked {
                rows = sorted.ids.as_ref().clone();
                if options.descending {
                    rows[..sorted.known].reverse();
                }
            } else {
                let included = hits.into_mask(self.index.len(), stop)?;
                if ranked && count > MAX_CANDIDATES {
                    let (rows, known) =
                        RowOrder::filtered(sorted, &included, options.descending, stop)?;
                    return Ok(SearchOutput::Ranked {
                        rows,
                        known,
                        membership: included,
                    });
                }
                let contains = |row: &u32| included[*row as usize / 64] & (1 << (*row % 64)) != 0;
                let (known, unknown) = sorted.ids.split_at(sorted.known);
                rows = Vec::with_capacity(count);
                if options.descending {
                    rows.par_extend(
                        known
                            .par_iter()
                            .rev()
                            .with_min_len(8192)
                            .copied()
                            .filter(contains),
                    );
                } else {
                    rows.par_extend(
                        known
                            .par_iter()
                            .with_min_len(8192)
                            .copied()
                            .filter(contains),
                    );
                }
                rows.par_extend(
                    unknown
                        .par_iter()
                        .with_min_len(8192)
                        .copied()
                        .filter(contains),
                );
            }
        }
        Ok(SearchOutput::Flat(SearchResult {
            rows,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            scanned_rows,
        }))
    }
    fn search_name_pool(
        &self,
        query: &str,
        options: &SearchOptions,
        matcher: &Matcher,
        matching_parents: Option<&[bool]>,
        membership: Option<&[u64]>,
        stop: SearchStop<'_>,
    ) -> Option<Hits> {
        let entries = &self.index.entries;
        if entries.len() < 100_000 {
            return None;
        }
        let (base, patches) = entries.compact_base();
        let folder_only = matching_parents.is_some() && query.ends_with(['/', '\\']);
        let path_glob = options.match_path && options.mode == SearchMode::Wildcard;
        let mixed_path_tail = matching_parents
            .and_then(|_| query.rsplit_once(['/', '\\']))
            .map(|(_, tail)| tail)
            .filter(|tail| !tail.is_empty());
        if options.match_path && matching_parents.is_none() && !path_glob {
            return None;
        }
        let bits = if folder_only {
            if base.names_have_separators() {
                // Unusual stored names can match across the parent boundary.
                return None;
            }
            Vec::new()
        } else {
            let literal = match options.mode {
                SearchMode::Plain => mixed_path_tail.unwrap_or(query),
                SearchMode::Wildcard if path_glob => query.rsplit(['*', '?', '/', '\\']).next()?,
                SearchMode::Wildcard => query.split(['*', '?']).max_by_key(|s| s.len())?,
                SearchMode::Regex => "",
            };
            if path_glob && literal.len() < 3 {
                return None;
            }
            let verify_name =
                literal.len() < 3 || (options.mode == SearchMode::Wildcard && !path_glob);
            matching_name_bits(
                base,
                literal,
                options.case_sensitive,
                verify_name.then_some(matcher),
                stop,
            )?
        };
        let eligible =
            |row: usize| membership.is_none_or(|bits| bits[row / 64] & (1 << (row % 64)) != 0);
        if stop.stopped() {
            return Some(Hits::Rows(Vec::new()));
        }
        let kind_matches = |is_dir: bool| match options.kind {
            EntryKind::All => true,
            EntryKind::Files => !is_dir,
            EntryKind::Folders => is_dir,
        };
        if !bits.is_empty() && !options.match_path {
            // Each worker writes whole words. Later patches can replace,
            // append or delete rows, including the last partial word.
            let mut words = vec![0u64; entries.len().div_ceil(64)];
            let live = &base.records[..entries.len().min(base.records.len())];
            words
                .par_iter_mut()
                .zip(live.par_chunks(64))
                .enumerate()
                .with_min_len(128)
                .for_each(|(i, (word, records))| {
                    let eligible = membership.map_or(u64::MAX, |m| m[i]);
                    if eligible == 0 || stop.stopped() {
                        return;
                    }
                    let mut hits = 0;
                    for (bit, record) in records.iter().enumerate() {
                        let offset = record.0[0];
                        let matched = bits[offset as usize / 256] >> ((offset / 4) % 64);
                        hits |= (matched & u64::from(kind_matches(record.is_dir()))) << bit;
                    }
                    *word = hits & eligible;
                });
            if let Some(patches) = patches {
                for (&row, entry) in patches {
                    if stop.stopped() {
                        return Some(Hits::Rows(Vec::new()));
                    }
                    let word = &mut words[row / 64];
                    let bit = 1 << (row % 64);
                    if eligible(row) && kind_matches(entry.is_dir) && matcher.matches(&entry.name) {
                        *word |= bit;
                    } else {
                        *word &= !bit;
                    }
                }
            }
            let len = words.iter().map(|w| w.count_ones() as usize).sum();
            return Some(Hits::Mask { words, len });
        }
        let by_parent =
            |parent: u32| matching_parents.is_some_and(|parents| parents[parent as usize]);
        let mut rows = Vec::new();
        if !bits.is_empty() || matching_parents.is_some_and(|parents| parents.contains(&true)) {
            let live_base = entries.len().min(base.records.len());
            rows = base.records[..live_base]
                .par_iter()
                .enumerate()
                .with_min_len(8192)
                .filter_map(|(row, record)| {
                    if !eligible(row) || stop.stopped() {
                        return None;
                    }
                    let offset = record.0[0];
                    let by_name = !bits.is_empty()
                        && bits[offset as usize / 256] & (1u64 << ((offset / 4) % 64)) != 0;
                    ((by_name || by_parent(record.parent())) && kind_matches(record.is_dir()))
                        .then_some(row as u32)
                })
                .collect();
        }
        if let Some(patches) = patches {
            let mut scratch = MatchScratch::new(matcher);
            rows.retain(|row| !patches.contains_key(&(*row as usize)));
            rows.extend(patches.iter().filter_map(|(&row, entry)| {
                let matches = eligible(row)
                    && kind_matches(entry.is_dir)
                    && (path_glob
                        || mixed_path_tail.is_some()
                        || by_parent(entry.parent)
                        || if folder_only {
                            entry.name.contains(['/', '\\'])
                                && scratch.matches_path(&self.index, entry.parent, &entry.name)
                        } else {
                            matcher.matches(&entry.name)
                        });
                matches.then_some(row as u32)
            }));
        }
        if path_glob || mixed_path_tail.is_some() {
            // The literal prefilter may also match unrelated filenames.
            // Only candidates outside a matched folder need path verification.
            rows = rows
                .into_par_iter()
                .with_min_len(1024)
                .map_init(
                    || MatchScratch::new(matcher),
                    |scratch, row| {
                        let (name, parent, _) = entries.name_parent_kind(row as usize);
                        (!stop.stopped()
                            && (by_parent(parent)
                                || scratch.matches_path(&self.index, parent, name)))
                        .then_some(row)
                    },
                )
                .filter_map(|row| row)
                .collect();
        }
        Some(Hits::Rows(rows))
    }
    fn reserve_order(&self, cache: &mut Vec<SortedRows>) {
        // Retain one alternate order when that array costs at most 16 MiB.
        let capacity = if self.index.len() <= 4 * 1024 * 1024 {
            2
        } else {
            1
        };
        if cache.len() == capacity {
            cache.remove(0);
        }
    }
    fn sorted_rows<'a>(
        &self,
        cache: &'a mut Vec<SortedRows>,
        field: SortField,
        stop: SearchStop<'_>,
    ) -> Result<&'a SortedRows, String> {
        stop.check()?;
        if let Some(slot) = cache.iter().position(|order| order.field == field) {
            let last = cache.len() - 1;
            cache.swap(slot, last);
        } else {
            self.reserve_order(cache);
            let mut ids: Vec<u32> = (0..self.index.len() as u32).collect();
            let known = self.sort_rows_checked(&mut ids, field, false, stop)?;
            cache.push(SortedRows {
                field,
                ids: Arc::new(ids),
                known,
            });
        }
        Ok(cache.last().unwrap())
    }
    #[cfg(test)]
    fn sort_rows(&self, rows: &mut [u32], field: SortField, descending: bool) -> usize {
        self.sort_rows_checked(rows, field, descending, SearchStop::default())
            .unwrap()
    }
    fn sort_rows_checked(
        &self,
        rows: &mut [u32],
        field: SortField,
        descending: bool,
        stop: SearchStop<'_>,
    ) -> Result<usize, String> {
        stop.check()?;
        // A selective path search can have ten hits in half a million
        // folders. Materialize just those paths until a full order is needed.
        if field == SortField::Path
            && self.folder_ranks.get().is_none()
            && rows.len() <= 4096
            && rows.len() <= self.index.folders.len() / 16
        {
            let mut paths: Vec<_> = rows
                .iter()
                .map(|&row| (self.index.parent_path(row as usize).to_lowercase(), row))
                .collect();
            paths.sort_unstable_by(|(pa, a), (pb, b)| {
                pa.cmp(pb)
                    .then_with(|| self.compare(*a as usize, *b as usize, SortField::Name, false))
            });
            if descending {
                paths.reverse();
            }
            for (row, (_, id)) in rows.iter_mut().zip(paths) {
                *row = id;
            }
            return Ok(rows.len());
        }
        if rows.len() < 4096 {
            if field == SortField::Path && rows.len() > 1 {
                self.folder_ranks_checked(stop)?;
            }
            rows.sort_unstable_by(|&a, &b| self.compare(a as usize, b as usize, field, descending));
            return Ok(if matches!(field, SortField::Name | SortField::Path) {
                rows.len()
            } else {
                rows.partition_point(|&row| known(self.index.entry(row as usize), field))
            });
        }
        let ranks = if field == SortField::Path {
            Some(self.folder_ranks_checked(stop)?)
        } else {
            None
        };
        let entries = &self.index.entries;
        let (base, patches) = entries.compact_base();
        let entries = if patches.is_none() { base } else { entries };
        let mut keys: Vec<SortKey> = rows
            .par_iter()
            .with_min_len(4096)
            .map(|&row| {
                let e = entries.entry(row as usize);
                if field == SortField::Name {
                    let bytes = folded_prefix::<12>(e.name);
                    return SortKey {
                        primary: u64::from_be_bytes(bytes[..8].try_into().unwrap()),
                        prefix: u32::from_be_bytes(bytes[8..].try_into().unwrap()),
                        row,
                    };
                }
                let value = match field {
                    SortField::Size => e.size.filter(|_| !e.is_dir).map(i128::from),
                    SortField::Created => e.created.map(i128::from),
                    SortField::Modified => e.modified.map(i128::from),
                    SortField::Path => Some(i128::from(ranks.unwrap()[e.parent as usize])),
                    SortField::Name => unreachable!(),
                };
                // Common metadata and the first four filename bytes fit in
                // one integer comparison. Outlying sizes and dates use all
                // 64 payload bits for their exact value. Missing values sort
                // last and still carry their filename prefix.
                let (number, payload) = match value {
                    Some(value) if value < 0 => (0, value as u64),
                    Some(value) if value >= i128::from(u32::MAX - 2) => {
                        (u32::MAX - 1, value as u64)
                    }
                    value => (
                        value.map_or(u32::MAX, |v| v as u32 + 1),
                        u64::from_be_bytes(folded_prefix(e.name)),
                    ),
                };
                SortKey {
                    primary: (u64::from(number) << 32) | (payload >> 32),
                    prefix: payload as u32,
                    row,
                }
            })
            .collect();
        stop.check()?;
        // An opening order can run in one parallel pass while Win32 creates
        // the controls. Keep bounded cancellation points on later keystrokes
        // and on larger initial snapshots, which take longer to partition.
        if stop.enabled() && !(stop.opening() && keys.len() <= 4 * 1024 * 1024) {
            primary_sort(&mut keys, stop);
        } else {
            keys.par_sort_unstable_by_key(|k| k.primary);
        }
        stop.check()?;
        // Resolve the known/unknown boundary before the tie groups reuse
        // their primary keys. Missing metadata stays last in both directions.
        let known = if field == SortField::Name {
            keys.len()
        } else {
            keys.partition_point(|key| (key.primary >> 32) as u32 != u32::MAX)
        };
        order_ties(&mut keys, entries, stop);
        stop.check()?;
        let source = &keys;
        rows.par_chunks_mut(8192).enumerate().for_each(|(i, out)| {
            if stop.stopped() {
                return;
            }
            let start = i * 8192;
            for (i, row) in out.iter_mut().enumerate() {
                let rank = start + i;
                let pos = if descending && rank < known {
                    known - rank - 1
                } else {
                    rank
                };
                *row = source[pos].row;
            }
        });
        stop.check()?;
        Ok(known)
    }
    fn folder_ranks(&self) -> &[u32] {
        self.folder_ranks_checked(SearchStop::default())
            .expect("uninterrupted folder ordering")
    }
    fn folder_ranks_checked(&self, stop: SearchStop<'_>) -> Result<&[u32], String> {
        if let Some(ranks) = self.folder_ranks.get() {
            return Ok(ranks);
        }
        stop.check()?;
        let folders = &self.index.folders;
        // Keep normalized paths in contiguous batches. Sorting borrows
        // those bytes, with no heap allocation per folder for ASCII paths.
        const BATCH: usize = 512;
        let blocks: Vec<_> = (0..folders.len().div_ceil(BATCH))
            .into_par_iter()
            .map(|block| {
                if stop.stopped() {
                    return (Vec::new(), Vec::new());
                }
                let first = block * BATCH;
                let last = (first + BATCH).min(folders.len());
                let mut bytes = Vec::with_capacity((last - first) * 64);
                let mut ends = Vec::with_capacity(last - first);
                let mut path = String::new();
                let mut ancestry = Vec::new();
                for id in first..last {
                    folders.write_path(id, &mut path, &mut ancestry);
                    if path.is_ascii() {
                        path.make_ascii_lowercase();
                        bytes.extend_from_slice(path.as_bytes());
                    } else {
                        bytes.extend_from_slice(path.to_lowercase().as_bytes());
                    }
                    ends.push(bytes.len());
                }
                (bytes, ends)
            })
            .collect();
        stop.check()?;
        let mut paths = Vec::with_capacity(folders.len());
        for (bytes, ends) in &blocks {
            let mut start = 0;
            for &end in ends {
                paths.push((&bytes[start..end], paths.len() as u32));
                start = end;
            }
        }
        if stop.enabled() {
            cancellable_sort(&mut paths, &|a, b| a.0.cmp(b.0), stop);
        } else {
            paths.par_sort_unstable_by(|a, b| a.0.cmp(b.0));
        }
        stop.check()?;
        let mut ranks = vec![0; paths.len()];
        let mut rank = 0;
        for i in 0..paths.len() {
            if i > 0 && paths[i - 1].0 != paths[i].0 {
                rank += 1;
            }
            ranks[paths[i].1 as usize] = rank;
        }
        stop.check()?;
        Ok(self.folder_ranks.get_or_init(|| Arc::new(ranks)))
    }
    pub(crate) fn compare_sparse_rows(
        &self,
        a: usize,
        b: usize,
        field: SortField,
        descending: bool,
    ) -> Ordering {
        if field == SortField::Path && self.folder_ranks.get().is_none() {
            let order = self
                .index
                .parent_path(a)
                .to_lowercase()
                .cmp(&self.index.parent_path(b).to_lowercase())
                .then_with(|| self.compare(a, b, SortField::Name, false));
            return if descending { order.reverse() } else { order };
        }
        self.compare(a, b, field, descending)
    }
    fn compare(&self, a: usize, b: usize, field: SortField, descending: bool) -> Ordering {
        let ea = self.index.entry(a);
        let eb = self.index.entry(b);
        let known_a = known(ea, field);
        let known_b = known(eb, field);
        if known_a != known_b {
            return known_b.cmp(&known_a);
        }
        let order = (if !known_a {
            Ordering::Equal
        } else {
            match field {
                SortField::Name => Ordering::Equal,
                SortField::Path => {
                    let ranks = self.folder_ranks();
                    ranks[ea.parent as usize].cmp(&ranks[eb.parent as usize])
                }
                SortField::Size => ea.size.cmp(&eb.size),
                SortField::Created => ea.created.cmp(&eb.created),
                SortField::Modified => ea.modified.cmp(&eb.modified),
            }
        })
        .then_with(|| case_cmp(ea.name, eb.name))
        .then_with(|| ea.parent.cmp(&eb.parent))
        .then_with(|| a.cmp(&b));
        if descending && known_a {
            order.reverse()
        } else {
            order
        }
    }
}
// Split only between equal-key groups. A single leaf walks many tiny
// groups without a separate Rayon job or a record lookup for every pair.
fn order_ties(keys: &mut [SortKey], entries: &crate::model::EntryStore, stop: SearchStop<'_>) {
    if stop.stopped() {
        return;
    }
    if keys.len() > 16384 {
        let mid = keys.len() / 2;
        let pivot = keys[mid].primary;
        let split = if keys[0].primary == pivot {
            keys.partition_point(|k| k.primary == pivot)
        } else {
            keys.partition_point(|k| k.primary < pivot)
        };
        if split < keys.len() {
            let (a, b) = keys.split_at_mut(split);
            rayon::join(
                || order_ties(a, entries, stop),
                || order_ties(b, entries, stop),
            );
            return;
        }
    }
    for group in keys.chunk_by_mut(|a, b| a.primary == b.primary) {
        if group.len() <= 1 {
            continue;
        }
        if group.len() == 2 && group[0].prefix != group[1].prefix {
            if group[0].prefix > group[1].prefix {
                group.swap(0, 1)
            }
            continue;
        }
        sort_ties(group, entries, stop);
    }
}

// Once a primary group is isolated its primary key is no longer needed.
// Store the name offset and parent there so comparisons stay in this small
// array. Many ties are the same interned filename in different folders.
fn sort_ties(ties: &mut [SortKey], entries: &crate::model::EntryStore, stop: SearchStop<'_>) {
    if stop.stopped() {
        return;
    }
    let (base, patches) = entries.compact_base();
    if patches.is_some() {
        cancellable_sort(
            ties,
            &|a, b| {
                a.prefix.cmp(&b.prefix).then_with(|| {
                    let (an, ap, _) = entries.name_parent_kind(a.row as usize);
                    let (bn, bp, _) = entries.name_parent_kind(b.row as usize);
                    case_cmp(an, bn)
                        .then_with(|| ap.cmp(&bp))
                        .then_with(|| a.row.cmp(&b.row))
                })
            },
            stop,
        );
        return;
    }
    let first = base.records[ties[0].row as usize].0[0];
    let mut same_name = true;
    for key in ties.iter_mut() {
        let record = &base.records[key.row as usize].0;
        same_name &= first == record[0];
        key.primary =
            (u64::from(record[0]) << 32) | u64::from(base.records[key.row as usize].parent());
    }
    let parent_and_row = |key: &SortKey| (key.primary << 32) | u64::from(key.row);
    if same_name {
        cancellable_sort(
            ties,
            &|a, b| parent_and_row(a).cmp(&parent_and_row(b)),
            stop,
        );
    } else {
        let compare = |a: &SortKey, b: &SortKey| {
            a.prefix.cmp(&b.prefix).then_with(|| {
                let ai = (a.primary >> 32) as u32;
                let bi = (b.primary >> 32) as u32;
                let order = if ai == bi {
                    Ordering::Equal
                } else {
                    case_cmp(base.name(ai), base.name(bi))
                };
                order.then_with(|| parent_and_row(a).cmp(&parent_and_row(b)))
            })
        };
        cancellable_sort(ties, &compare, stop);
    }
}

// Split once around a sampled pivot, checking for replacement at every
// block. Selecting the exact median on each level scans most keys twice.
fn split_keys(rows: &mut [SortKey], pivot: u64, stop: SearchStop<'_>) -> usize {
    if stop.stopped() {
        return 0;
    }
    if rows.len() > 32_768 {
        let (a, b) = rows.split_at_mut(rows.len() / 2);
        let (i, j) = rayon::join(|| split_keys(a, pivot, stop), || split_keys(b, pivot, stop));
        // Swap only the misplaced ranges. The equal keys may land on either side.
        let len = (a.len() - i).min(j);
        a[i..i + len].swap_with_slice(&mut b[j - len..j]);
        return i + j;
    }
    let (mut left, mut right) = (0, rows.len());
    while left < right {
        while left < right && rows[left].primary < pivot {
            left += 1;
        }
        while left < right && rows[right - 1].primary > pivot {
            right -= 1;
        }
        if left < right {
            right -= 1;
            rows.swap(left, right);
            left += 1;
        }
    }
    left
}
fn primary_sort(rows: &mut [SortKey], stop: SearchStop<'_>) {
    if stop.stopped() {
        return;
    }
    if rows.len() <= 262_144 {
        rows.par_sort_unstable_by_key(|k| k.primary);
        return;
    }
    let mut sample: [u64; 17] =
        std::array::from_fn(|i| rows[(2 * i + 1) * rows.len() / 34].primary);
    sample.sort_unstable();
    if sample[0] == sample[16]
        && rows
            .par_chunks(8192)
            .all(|chunk| stop.stopped() || chunk.iter().all(|k| k.primary == sample[8]))
    {
        return;
    }
    let mut split = split_keys(rows, sample[8], stop);
    if stop.stopped() {
        return;
    }
    if split < rows.len() / 8 || split > rows.len() * 7 / 8 {
        split = rows.len() / 2;
        rows.select_nth_unstable_by_key(split, |k| k.primary);
    }
    let (left, right) = rows.split_at_mut(split);
    rayon::join(|| primary_sort(left, stop), || primary_sort(right, stop));
}

// Partition large orders between cancellation points. Both branches stop
// before sorting another leaf once the UI publishes a newer sequence.
fn cancellable_sort<T: Send>(
    rows: &mut [T],
    cmp: &(impl Fn(&T, &T) -> Ordering + Sync),
    stop: SearchStop<'_>,
) {
    if stop.stopped() {
        return;
    }
    // Bound each indivisible sort while retaining Rayon's fast parallel sorter inside a leaf.
    if rows.len() <= 128 {
        rows.sort_unstable_by(cmp);
        return;
    }
    if rows.len() <= 131_072 {
        rows.par_sort_unstable_by(cmp);
        return;
    }
    let (left, _, right) = rows.select_nth_unstable_by(rows.len() / 2, cmp);
    rayon::join(
        || cancellable_sort(left, cmp, stop),
        || cancellable_sort(right, cmp, stop),
    );
}

fn known(entry: EntryView<'_>, field: SortField) -> bool {
    match field {
        SortField::Size => !entry.is_dir && entry.size.is_some(),
        SortField::Created => entry.created.is_some(),
        SortField::Modified => entry.modified.is_some(),
        SortField::Name | SortField::Path => true,
    }
}
fn folded_prefix<const N: usize>(name: &str) -> [u8; N] {
    if let Some(bytes) = name.as_bytes().first_chunk::<N>() {
        if bytes.is_ascii() {
            let mut key = *bytes;
            key.make_ascii_lowercase();
            return key;
        }
    }
    let mut key = [0; N];
    let length = N.min(name.len());
    let prefix = &name.as_bytes()[..length];
    if prefix.is_ascii() {
        key[..length].copy_from_slice(prefix);
        key.make_ascii_lowercase();
        return key;
    }
    // UTF-8 byte order agrees with scalar order. Use the same character-by-
    // character lowercase expansion as case_cmp, including multi-scalar folds.
    let mut used = 0;
    for ch in name.chars().flat_map(char::to_lowercase) {
        let mut utf8 = [0; 4];
        let bytes = ch.encode_utf8(&mut utf8).as_bytes();
        let take = bytes.len().min(N - used);
        key[used..used + take].copy_from_slice(&bytes[..take]);
        used += take;
        if used == N {
            break;
        }
    }
    key
}
fn case_cmp(mut a: &str, mut b: &str) -> Ordering {
    while let (Some(left), Some(right)) = (
        a.as_bytes().first_chunk::<8>(),
        b.as_bytes().first_chunk::<8>(),
    ) {
        if !left.is_ascii() || !right.is_ascii() {
            break;
        }
        if left != right {
            let (mut aa, mut bb) = (*left, *right);
            aa.make_ascii_lowercase();
            bb.make_ascii_lowercase();
            let cmp = aa.cmp(&bb);
            if cmp != Ordering::Equal {
                return cmp;
            }
        }
        a = &a[8..];
        b = &b[8..];
    }
    // Short ASCII prefixes often decide the comparison, even in Unicode names.
    for (i, (left, right)) in a.bytes().zip(b.bytes()).enumerate() {
        if !left.is_ascii() || !right.is_ascii() {
            return a[i..]
                .chars()
                .flat_map(char::to_lowercase)
                .cmp(b[i..].chars().flat_map(char::to_lowercase));
        }
        let order = left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase());
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

/// The literal after the final wildcard must match the filename even in path
/// mode, provided it contains no separator. This lets an extension mismatch
/// skip both traversing the parent folder tree and running the full matcher.
struct WildcardEnding<'a> {
    suffix: &'a [u8],
    case_sensitive: bool,
    whole_pattern: bool,
}
impl<'a> WildcardEnding<'a> {
    fn new(query: &'a str, options: &SearchOptions) -> Option<Self> {
        if options.mode != SearchMode::Wildcard {
            return None;
        }
        let pos = query.rfind(['*', '?'])? + 1;
        let suffix = &query[pos..];
        if suffix.is_empty() || suffix.contains(['/', '\\']) || !suffix.is_ascii() {
            return None;
        }
        Some(Self {
            suffix: suffix.as_bytes(),
            whole_pattern: query[..pos].bytes().all(|b| b == b'*'),
            case_sensitive: options.case_sensitive,
        })
    }
    fn check(&self, name: &str) -> Option<bool> {
        let Some(start) = name.len().checked_sub(self.suffix.len()) else {
            return Some(false);
        };
        let tail = &name.as_bytes()[start..];
        let matched = if self.case_sensitive {
            tail == self.suffix
        } else if tail.is_ascii() {
            tail.eq_ignore_ascii_case(self.suffix)
        } else {
            // Characters such as K and ſ can match ASCII under Unicode folding.
            return None;
        };
        (!matched || self.whole_pattern).then_some(matched)
    }
}

fn invariant_literal(text: &str) -> bool {
    text.chars().all(|c| {
        (c.is_ascii() && !c.is_ascii_alphabetic())
            || matches!(c,'가'..='힣'|'ㄱ'..='ㅣ'|'\u{1100}'..='\u{11ff}')
    })
}
fn ascii_foldable(s: &str) -> bool {
    s.is_ascii()
        && !s
            .bytes()
            .any(|b| matches!(b.to_ascii_lowercase(), b'k' | b's'))
}
// Search for the last byte first. For short literal suffixes this skips
// unrelated filenames with the same common prefix. K and S keep Unicode
// matching because Kelvin sign and long s fold to these letters.
fn find_ascii(bytes: &[u8], pattern: &[u8]) -> Option<usize> {
    let (&last, head) = pattern.split_last()?;
    let rest = bytes.get(head.len()..)?;
    memchr::memchr2_iter(last.to_ascii_lowercase(), last.to_ascii_uppercase(), rest)
        .find(|&i| bytes[i..i + head.len()].eq_ignore_ascii_case(head))
}
#[derive(Clone)]
enum PoolProbe<'a> {
    Exact(Arc<memchr::memmem::Finder<'a>>),
    Ascii(&'a [u8]),
    Folded(regex::bytes::Regex),
}
impl<'a> PoolProbe<'a> {
    fn new(literal: &'a str, case: bool) -> Option<Self> {
        if case || invariant_literal(literal) {
            Some(Self::Exact(Arc::new(memchr::memmem::Finder::new(
                literal.as_bytes(),
            ))))
        } else if literal.len() <= 64 && ascii_foldable(literal) {
            Some(Self::Ascii(literal.as_bytes()))
        } else {
            regex::bytes::RegexBuilder::new(&regex::escape(literal))
                .case_insensitive(true)
                .size_limit(8 * 1024 * 1024)
                .build()
                .ok()
                .map(Self::Folded)
        }
    }
    fn locate(&self, bytes: &[u8], at: usize) -> Option<std::ops::Range<usize>> {
        let (start, len) = match self {
            Self::Exact(f) => (at + f.find(&bytes[at..])?, f.needle().len()),
            Self::Ascii(t) => (at + find_ascii(&bytes[at..], t)?, t.len()),
            Self::Folded(re) => return re.find_at(bytes, at).map(|m| m.range()),
        };
        Some(start..start + len)
    }
}
fn matching_name_bits(
    base: &crate::model::EntryStore,
    literal: &str,
    case_sensitive: bool,
    verify_name: Option<&Matcher>,
    stop: SearchStop<'_>,
) -> Option<Vec<u64>> {
    let probe = if literal.len() >= 3 {
        Some(PoolProbe::new(literal, case_sensitive)?)
    } else {
        None
    };
    // A four-byte length separates adjacent names, so their offsets map to
    // different bits. Each worker owns its words, including boundary names.
    const WORDS_PER_CHUNK: usize = 256;
    let blocks = base.name_blocks();
    let mut bits = vec![0u64; base.names.len().div_ceil(256)];
    bits.par_chunks_mut(WORDS_PER_CHUNK)
        .enumerate()
        .for_each_init(
            || (probe.clone(), verify_name.cloned()),
            |(probe, verify_name), (chunk, words)| {
                if stop.stopped() {
                    return;
                }
                let start = chunk * WORDS_PER_CHUNK * 256;
                let end = (start + words.len() * 256).min(base.names.len());
                let mut header = blocks[blocks.partition_point(|&b| b <= start) - 1];
                while header < start {
                    header += 4 + base.name(header as u32).len();
                }
                let mut include = |header: usize| {
                    words[(header - start) / 256] |= 1u64 << ((header / 4) % 64);
                };
                if let Some(probe) = probe {
                    // Include the tail of a name straddling the end of this worker's words.
                    let search_end = blocks[blocks.partition_point(|&b| b < end)];
                    let bytes = &base.names[..search_end];
                    let mut search_at = header;
                    while header < end
                        && let Some(found) = probe.locate(bytes, search_at)
                    {
                        // Prefixes contain arbitrary binary lengths. If a probe starts
                        // in one, restart at the filename to preserve overlapping hits.
                        let mut name = base.name(header as u32);
                        while found.start >= header + 4 + name.len() {
                            header += 4 + name.len();
                            if header >= end {
                                return;
                            }
                            name = base.name(header as u32);
                        }
                        let name_end = header + 4 + name.len();
                        if found.start < header + 4 {
                            search_at = header + 4;
                            continue;
                        }
                        if found.end <= name_end
                            && verify_name.as_ref().is_none_or(|m| m.matches(name))
                        {
                            include(header);
                        }
                        header = name_end;
                        search_at = name_end;
                    }
                } else {
                    let matcher = verify_name.as_ref().expect("per-name scan needs a matcher");
                    while header < end {
                        let name = base.name(header as u32);
                        if matcher.matches(name) {
                            include(header);
                        }
                        header += 4 + name.len();
                    }
                }
            },
        );
    if bits.iter().all(|&word| word == 0) {
        bits.clear();
    }
    Some(bits)
}

#[derive(Clone)]
enum Matcher {
    All,
    Extensions(Arc<query::Extensions>),
    AsciiLetter(u8),
    AsciiPair([u8; 2]),
    AsciiTriple([u8; 3]),
    Ascii(Box<[u8]>),
    Plain(Arc<memchr::memmem::Finder<'static>>),
    Wildcard(Vec<u8>),
    Prefix(Vec<u8>),
    Suffix(Vec<u8>),
    Exact(Vec<u8>),
    Regex(Regex),
}
struct MatchScratch {
    matcher: Matcher,
    path: String,
    ancestry: Vec<u32>,
    parent: Option<u32>,
    parent_len: usize,
    folded_parent: String,
}
impl MatchScratch {
    fn matches_path(&mut self, index: &Index, parent: u32, name: &str) -> bool {
        self.set_parent(index, parent);
        self.path.push_str(name);
        self.matcher.matches(&self.path)
    }
    fn new(matcher: &Matcher) -> Self {
        Self {
            matcher: matcher.clone(),
            path: String::new(),
            ancestry: Vec::new(),
            parent: None,
            parent_len: 0,
            folded_parent: String::new(),
        }
    }
    fn normalized_parent(&mut self, index: &Index, parent: u32) -> &str {
        self.set_parent(index, parent);
        if self.folded_parent.is_empty() {
            if self.path.is_ascii() && !self.path.contains('/') {
                self.folded_parent.push_str(&self.path);
                self.folded_parent.make_ascii_lowercase();
            } else {
                self.folded_parent = self.path.replace('/', "\\").to_lowercase();
            }
        }
        &self.folded_parent
    }
    fn set_parent(&mut self, index: &Index, parent: u32) {
        if self.parent == Some(parent) {
            self.path.truncate(self.parent_len);
            return;
        }
        index
            .folders
            .write_path(parent as usize, &mut self.path, &mut self.ancestry);
        if !self.path.is_empty() && !self.path.ends_with(['\\', '/']) {
            self.path.push('\\');
        }
        self.folded_parent.clear();
        self.parent = Some(parent);
        self.parent_len = self.path.len();
    }
}
impl Matcher {
    fn new(query: &str, options: &SearchOptions) -> Result<Self, String> {
        if query.is_empty() {
            return Ok(Self::All);
        }
        if options.mode == SearchMode::Wildcard && query.bytes().all(|b| b == b'*') {
            return Ok(Self::All);
        }
        if options.mode == SearchMode::Regex {
            return RegexBuilder::new(query)
                .case_insensitive(!options.case_sensitive)
                .size_limit(8 * 1024 * 1024)
                .build()
                .map(Self::Regex)
                .map_err(|e| format!("정규식 오류: {e}"));
        }
        if options.mode == SearchMode::Plain && invariant_literal(query) {
            return Ok(Self::Plain(Arc::new(
                memchr::memmem::Finder::new(query.as_bytes()).into_owned(),
            )));
        }
        if !options.case_sensitive {
            // Single letters handle their Unicode folds in one scan. For a
            // longer literal containing K or S, keep the Unicode regex matcher.
            if options.mode == SearchMode::Plain && query.len() <= 3 {
                let simple_letter = |b: &u8| {
                    b.is_ascii_alphabetic()
                        && (query.len() == 1 || !matches!(b.to_ascii_lowercase(), b'k' | b's'))
                };
                if query.as_bytes().iter().all(simple_letter) {
                    let lower = u8::to_ascii_lowercase;
                    return Ok(match query.as_bytes() {
                        [a] => Self::AsciiLetter(lower(a)),
                        [a, b] => Self::AsciiPair([lower(a), lower(b)]),
                        [a, b, c] => Self::AsciiTriple([lower(a), lower(b), lower(c)]),
                        _ => unreachable!(),
                    });
                }
            }
            if options.mode == SearchMode::Plain && query.len() <= 64 && ascii_foldable(query) {
                return Ok(Self::Ascii(query.as_bytes().into()));
            }
            let expression = if options.mode == SearchMode::Wildcard {
                let mut expression = String::new();
                if !query.starts_with('*') {
                    expression.push_str(r"\A");
                }
                for c in query.trim_matches('*').chars() {
                    match c {
                        '*' => expression.push_str(".*"),
                        '?' => expression.push('.'),
                        c => expression.push_str(&regex::escape(&c.to_string())),
                    }
                }
                if !query.ends_with('*') {
                    expression.push_str(r"\z");
                }
                expression
            } else {
                regex::escape(query)
            };
            return RegexBuilder::new(&expression)
                .case_insensitive(true)
                .dot_matches_new_line(true)
                .size_limit(8 * 1024 * 1024)
                .build()
                .map(Self::Regex)
                .map_err(|e| format!("검색식 오류: {e}"));
        }
        if options.mode == SearchMode::Wildcard {
            let middle = query.trim_matches('*');
            if !middle.contains(['*', '?']) {
                let leading = query.starts_with('*');
                let trailing = query.ends_with('*');
                return Ok(match (leading, trailing) {
                    (true, true) if middle.is_empty() => Self::All,
                    (true, true) => Self::Plain(Arc::new(
                        memchr::memmem::Finder::new(middle.as_bytes()).into_owned(),
                    )),
                    (true, false) => Self::Suffix(middle.as_bytes().to_vec()),
                    (false, true) => Self::Prefix(middle.as_bytes().to_vec()),
                    (false, false) => Self::Exact(middle.as_bytes().to_vec()),
                });
            }
            return Ok(Self::Wildcard(query.as_bytes().to_vec()));
        }
        Ok(Self::Plain(Arc::new(
            memchr::memmem::Finder::new(query.as_bytes()).into_owned(),
        )))
    }
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::All => true,
            Self::Extensions(set) => set.matches(text),
            Self::AsciiLetter(b) => {
                // A single ASCII letter can also match a long s or Kelvin sign.
                // Scan once for both cases and the leading byte of that fold.
                let bytes = text.as_bytes();
                let extra = match *b {
                    b'k' => "K".as_bytes(),
                    b's' => "ſ".as_bytes(),
                    _ => return memchr::memchr2(*b, b.to_ascii_uppercase(), bytes).is_some(),
                };
                memchr::memchr3_iter(*b, b.to_ascii_uppercase(), extra[0], bytes)
                    .any(|i| bytes[i] != extra[0] || bytes[i..].starts_with(extra))
            }
            Self::AsciiTriple([first, second, third]) => {
                let bytes = text.as_bytes();
                memchr::memchr2_iter(*first, first.to_ascii_uppercase(), bytes).any(|i| {
                    matches!(bytes.get(i+1..i+3), Some([b, c])
                        if b.eq_ignore_ascii_case(second) && c.eq_ignore_ascii_case(third))
                })
            }
            Self::AsciiPair([first, second]) => {
                let bytes = text.as_bytes();
                memchr::memchr2_iter(*first, first.to_ascii_uppercase(), bytes).any(|i| {
                    bytes
                        .get(i + 1)
                        .is_some_and(|b| b.eq_ignore_ascii_case(second))
                })
            }
            Self::Ascii(s) => find_ascii(text.as_bytes(), s).is_some(),
            Self::Plain(finder) => finder.find(text.as_bytes()).is_some(),
            Self::Wildcard(pattern) => wildcard(pattern, text),
            Self::Prefix(needle) => text.as_bytes().starts_with(needle),
            Self::Suffix(needle) => text.as_bytes().ends_with(needle),
            Self::Exact(needle) => text.as_bytes() == needle,
            Self::Regex(regex) => regex.is_match(text),
        }
    }
}

fn wildcard(pattern: &[u8], text: &str) -> bool {
    let next_char = |mut offset: usize| {
        offset += 1;
        while !text.is_char_boundary(offset) {
            offset += 1;
        }
        offset
    };
    let (mut p, mut t) = (0, 0);
    let (mut star, mut retry) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = t;
        } else if p < pattern.len() && pattern[p] == b'?' {
            p += 1;
            t = next_char(t);
        } else if p < pattern.len() && pattern[p] == text.as_bytes()[t] {
            p += 1;
            t += 1;
        } else if let Some(previous_star) = star {
            // The retry cursor always advances by one Unicode scalar, making ?
            // one Korean character as well as one ASCII character.
            if retry >= text.len() {
                return false;
            }
            retry = next_char(retry);
            t = retry;
            p = previous_star + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn updated_full_list_warms_both_directions_and_keeps_missing_dates_last() {
        let mut index = engine().index().materialized();
        for i in 0..4200 {
            let mut entry = index.entry(0).to_owned();
            entry.modified = (i % 7 != 0).then_some(i % 13);
            index.entries.push(entry);
        }
        let previous = SearchEngine::new(Arc::new(index));
        let mut updated = previous.index().as_ref().clone();
        updated.entries.retain(|e| e.name != "{{변수}}.txt");
        let reference = SearchEngine::new(Arc::new(updated.clone()));
        let next = SearchEngine::new(Arc::new(updated));
        let mut options = SearchOptions::default();
        let old = previous.search("", &options).unwrap();
        let result = next
            .search_after_update(&previous, &old.rows, "", &options)
            .unwrap()
            .unwrap();
        assert_eq!(result.rows, reference.search("", &options).unwrap().rows);
        assert!(!next.sorted.lock().unwrap().is_empty());
        options.descending = false;
        assert_eq!(
            next.search("", &options).unwrap().rows,
            reference.search("", &options).unwrap().rows
        );
    }
    #[test]
    fn sparse_updates_match_full_search_after_removals_moves_and_additions() {
        let original = engine();
        let mut old = original.index().as_ref().clone();
        old.entries.set_parent(2, 0);
        old.entries.retain(|e| e.name != "Documents");
        let old = SearchEngine::new(Arc::new(old));
        let mut next = original.index().as_ref().clone();
        next.entries.set_parent(0, 1);
        next.entries.retain(|entry| entry.name != "{{변수}}.txt");
        for size in [None, Some(0), Some(u64::MAX)] {
            next.entries.push(crate::model::Entry {
                name: "새 보고서.pdf".into(),
                parent: 0,
                size,
                modified: Some(-12),
                created: None,
                is_dir: false,
            });
        }
        let next = SearchEngine::new(Arc::new(next));
        for field in [
            SortField::Name,
            SortField::Size,
            SortField::Path,
            SortField::Modified,
            SortField::Created,
        ] {
            for descending in [true, false] {
                for (mode, query) in [
                    (SearchMode::Plain, ""),
                    (SearchMode::Plain, "보고서"),
                    (SearchMode::Wildcard, "*.pdf"),
                    (SearchMode::Regex, "pdf$"),
                ] {
                    let options = SearchOptions {
                        sort: field,
                        descending,
                        mode,
                        match_path: true,
                        ..Default::default()
                    };
                    let before = old.search(query, &options).unwrap();
                    let incremental = next
                        .search_after_update(&old, &before.rows, query, &options)
                        .unwrap()
                        .unwrap();
                    assert_eq!(incremental.rows, next.search(query, &options).unwrap().rows);
                    assert!(incremental.scanned_rows < next.index().len());
                }
            }
        }
        let unrelated = engine();
        assert!(
            next.search_after_update(&unrelated, &[], "", &SearchOptions::default())
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn sparse_updates_resort_new_parent_ids_even_with_cached_path_ranks() {
        let base = engine();
        let overlay = |folder: &str| {
            let mut index = base.index().as_ref().clone();
            let id = index.folders.intern_path(folder);
            index.entries.push(Entry {
                name: "신규 보고서.txt".into(),
                parent: id,
                size: Some(5),
                modified: None,
                created: None,
                is_dir: false,
            });
            SearchEngine::new(Arc::new(index))
        };
        let before = overlay(r"Z:\old");
        let after = overlay(r"A:\new");
        before.folder_ranks();
        for query in ["", "new", "old", "보고서"] {
            for descending in [false, true] {
                let opts = SearchOptions {
                    sort: SortField::Path,
                    match_path: true,
                    descending,
                    ..Default::default()
                };
                let previous = before.search(query, &opts).unwrap();
                let result = after
                    .search_after_update(&before, &previous.rows, query, &opts)
                    .unwrap()
                    .expect("shared records should not require a full sort");
                assert_eq!(result.rows, after.search(query, &opts).unwrap().rows);
            }
        }
    }
    use crate::model::Entry;

    fn engine() -> SearchEngine {
        let entries = [
            ("보고서_한글.PDF", 0, Some(20), Some(100), Some(300), false),
            ("보고서_12.pdf", 0, Some(10), Some(200), None, false),
            ("{{변수}}.txt", 1, None, None, Some(200), false),
            ("Documents", 0, Some(999), Some(50), Some(100), true),
        ]
        .into_iter()
        .map(|(name, parent, size, created, modified, is_dir)| Entry {
            name: name.into(),
            parent,
            size,
            created,
            modified,
            is_dir,
        })
        .collect();
        SearchEngine::new(Arc::new(Index {
            entries,
            folders: vec!["C:\\자료".into(), "D:\\Archive".into()].into(),
            ..Default::default()
        }))
    }

    #[test]
    fn pooled_search_matches_individual_names_across_blocks_and_shared_overrides() {
        let mut index = Index {
            folders: vec![r"C:\one".into()].into(),
            entries: (0..100_020)
                .map(|i| Entry {
                    name: match i % 997 {
                        0 => "보고서_Kelvin.pdf".into(),
                        1 => "repeated-alias".into(),
                        2 => "AA".into(),
                        _ => format!("doc-{:04}.TXT", i % 4096),
                    },
                    parent: 0,
                    size: None,
                    modified: None,
                    created: None,
                    is_dir: i % 2 == 0,
                })
                .collect(),
            ..Default::default()
        };
        index.share();
        index.entries.retain(|e| e.name != "repeated-alias");
        for i in 0..250 {
            index.entries.push(Entry {
                name: if i == 0 {
                    r"unusual\embedded\a.txt"
                } else {
                    "patched_보고서.txt"
                }
                .into(),
                parent: 0,
                size: None,
                modified: None,
                created: None,
                is_dir: false,
            });
        }
        let engine = SearchEngine::new(Arc::new(index));
        for (mode, query, kind) in [
            (SearchMode::Plain, "kelvin", EntryKind::All),
            (SearchMode::Plain, "re", EntryKind::All),
            (SearchMode::Plain, "r", EntryKind::Folders),
            (SearchMode::Plain, "k", EntryKind::All),
            (SearchMode::Regex, r"(?i)^doc-.*\d\.txt$", EntryKind::All),
            (SearchMode::Regex, r"\A\z|_K", EntryKind::Files),
            (SearchMode::Wildcard, "*.?x?", EntryKind::Files),
            (SearchMode::Plain, "보고서", EntryKind::Files),
            (SearchMode::Plain, "repeated-alias", EntryKind::All),
            (SearchMode::Plain, "\0\0\0", EntryKind::All),
            (SearchMode::Wildcard, "*.PDF", EntryKind::Folders),
            (SearchMode::Wildcard, "patched*TXT", EntryKind::Files),
        ] {
            let options = SearchOptions {
                mode,
                kind,
                ..Default::default()
            };
            let matcher = Matcher::new(query, &options).unwrap();
            let mut pooled = engine
                .search_name_pool(query, &options, &matcher, None, None, SearchStop::default())
                .unwrap()
                .into_rows(SearchStop::default())
                .unwrap();
            pooled.sort_unstable();
            let expected: Vec<_> = engine
                .index
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    matcher.matches(e.name)
                        && match kind {
                            EntryKind::All => true,
                            EntryKind::Files => !e.is_dir,
                            EntryKind::Folders => e.is_dir,
                        }
                })
                .map(|(row, _)| row as u32)
                .collect();
            assert_eq!(pooled, expected, "{query:?}");
        }
        let path = SearchOptions {
            match_path: true,
            ..Default::default()
        };
        assert_eq!(engine.search(r"\embedded\", &path).unwrap().rows.len(), 1);
        assert_eq!(
            engine
                .search(
                    r"*\one\*kelvin.pdf",
                    &SearchOptions {
                        match_path: true,
                        mode: SearchMode::Wildcard,
                        ..Default::default()
                    }
                )
                .unwrap()
                .rows,
            engine
                .search(
                    r"\\one\\.*kelvin\.pdf\z",
                    &SearchOptions {
                        match_path: true,
                        mode: SearchMode::Regex,
                        ..Default::default()
                    }
                )
                .unwrap()
                .rows
        );
        assert_eq!(
            engine.search("one", &path).unwrap().rows.len(),
            engine.index.len()
        );
        assert_eq!(
            engine.search("kelvin", &path).unwrap().rows,
            engine
                .search("kelvin", &SearchOptions::default())
                .unwrap()
                .rows
        );
        for (glob, literal, in_path) in [
            ("**one**", "one", true),
            (r"*one\doc*", r"one\doc", true),
            (r"*embedded\a.txt*", r"embedded\a.txt", true),
            ("*Kelvin*", "Kelvin", false),
        ] {
            let options = SearchOptions {
                match_path: in_path,
                ..Default::default()
            };
            let all: Vec<_> = (0..engine.index.len() as u32).collect();
            let expected = engine
                .search_candidates(literal, &options, Some(&all), false)
                .unwrap()
                .rows;
            assert_eq!(engine.search(literal, &options).unwrap().rows, expected);
            let wildcard = SearchOptions {
                mode: SearchMode::Wildcard,
                ..options
            };
            assert_eq!(engine.search(glob, &wildcard).unwrap().rows, expected);
        }
        assert_eq!(
            engine
                .search(
                    "*.txt",
                    &SearchOptions {
                        mode: SearchMode::Wildcard,
                        ..path
                    }
                )
                .unwrap()
                .rows,
            engine
                .search(
                    "*.txt",
                    &SearchOptions {
                        mode: SearchMode::Wildcard,
                        ..Default::default()
                    }
                )
                .unwrap()
                .rows
        );
    }

    #[test]
    fn incremental_queries_preserve_results_and_do_not_narrow_suffixes_or_regex_alternatives() {
        let engine = Arc::new(engine());
        let mut session = SearchSession::default();
        let mut options = SearchOptions::default();
        let first = session.search(&engine, "보", &options).unwrap();
        let next = session.search(&engine, "보고", &options).unwrap();
        assert_eq!(next.scanned_rows, first.rows.len());
        assert_eq!(next.rows, engine.search("보고", &options).unwrap().rows);
        assert_eq!(
            session
                .search(&engine, "보", &options)
                .unwrap()
                .scanned_rows,
            engine.index.len()
        );
        options.mode = SearchMode::Wildcard;
        session.search(&engine, "*.p", &options).unwrap();
        let suffix = session.search(&engine, "*.pdf", &options).unwrap();
        assert_eq!(suffix.rows.len(), 2);
        assert_eq!(suffix.scanned_rows, engine.index.len());
        session.search(&engine, "*보*", &options).unwrap();
        let contains = session.search(&engine, "*보고*", &options).unwrap();
        assert_eq!(contains.scanned_rows, 2);
        options.mode = SearchMode::Regex;
        session.search(&engine, "PDF", &options).unwrap();
        let alternatives = session.search(&engine, "PDF|txt", &options).unwrap();
        assert_eq!(
            alternatives.rows,
            engine.search("PDF|txt", &options).unwrap().rows
        );
        assert_eq!(alternatives.scanned_rows, engine.index.len());
        assert!(session.search(&engine, "[", &options).is_err());
        assert!(session.previous.is_none());
    }
    #[test]
    fn candidate_cache_respects_options_sort_order_and_index_identity_without_owning_an_index() {
        let engine = Arc::new(engine());
        let mut session = SearchSession::default();
        let mut options = SearchOptions::default();
        session.search(&engine, "보고", &options).unwrap();
        for field in [
            SortField::Name,
            SortField::Path,
            SortField::Size,
            SortField::Created,
            SortField::Modified,
        ] {
            options.sort = field;
            for descending in [true, false] {
                options.descending = descending;
                assert_eq!(
                    session.search(&engine, "보고", &options).unwrap().rows,
                    engine.search("보고", &options).unwrap().rows
                );
            }
        }
        options.case_sensitive = true;
        assert_eq!(
            session
                .search(&engine, "보고", &options)
                .unwrap()
                .scanned_rows,
            engine.index.len()
        );
        assert_eq!(Arc::strong_count(&engine), 1);
        let weak = Arc::downgrade(&engine);
        drop(engine);
        assert!(weak.upgrade().is_none());
        let replacement = Arc::new(super::tests::engine());
        assert_eq!(
            session
                .search(&replacement, "보고서", &options)
                .unwrap()
                .scanned_rows,
            replacement.index.len()
        );
    }
    #[test]
    fn broad_candidates_are_not_retained_and_zero_matches_can_safely_narrow() {
        let entries = (0..MAX_CANDIDATES + 1)
            .map(|i| Entry {
                name: format!("file_{i}.txt"),
                parent: 0,
                size: None,
                created: None,
                modified: None,
                is_dir: false,
            })
            .collect();
        let engine = Arc::new(SearchEngine::new(Arc::new(Index::from_parts(
            entries,
            vec![r"C:\data".into()],
        ))));
        let mut session = SearchSession::default();
        let options = SearchOptions::default();
        session.search(&engine, "", &options).unwrap();
        assert!(session.previous.is_none());
        assert!(
            session
                .search(&engine, "notfound", &options)
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(
            session
                .search(&engine, "notfound_more", &options)
                .unwrap()
                .scanned_rows,
            0
        );
    }
    #[test]
    fn parallel_full_path_scratch_matches_reference_unicode_regex_and_wildcard_semantics() {
        let folders = vec![
            r"C:\자료".into(),
            r"D:\한글\새 폴더".into(),
            r"\\server\share\folder".into(),
            r"C:\".into(),
        ];
        let entries = (0..100_010)
            .map(|i| Entry {
                name: format!(
                    "{}_{}.{}",
                    ["보고서", "File", "Kelvin", "ſample"][i % 4],
                    i,
                    if i % 2 == 0 { "PDF" } else { "txt" }
                ),
                parent: (i % 4) as u32,
                size: None,
                created: None,
                modified: Some(i as i64),
                is_dir: false,
            })
            .collect();
        let engine = SearchEngine::new(Arc::new(Index::from_parts(entries, folders)));
        for (query, mode) in [
            (r"자료\보고서", SearchMode::Plain),
            (r"*한글\*?.txt", SearchMode::Wildcard),
            (r"\.(pdf|txt)$", SearchMode::Regex),
            ("kelvin", SearchMode::Plain),
        ] {
            for case_sensitive in [true, false] {
                let options = SearchOptions {
                    mode,
                    match_path: true,
                    case_sensitive,
                    ..Default::default()
                };
                let matcher = Matcher::new(query, &options).unwrap();
                let mut expected: Vec<u32> = (0..engine.index.len() as u32)
                    .filter(|&row| matcher.matches(&engine.index.full_path(row as usize)))
                    .collect();
                expected.sort_unstable_by(|&a, &b| {
                    engine.compare(a as usize, b as usize, options.sort, options.descending)
                });
                assert_eq!(
                    engine.search(query, &options).unwrap().rows,
                    expected,
                    "{query} / {case_sensitive}"
                );
            }
        }
    }

    #[test]
    fn primary_partition_orders_every_row_including_pivot_duplicates() {
        use std::sync::atomic::AtomicU64;
        let latest = AtomicU64::new(7);
        let stop = SearchStop::new(&latest, 7);
        const COUNT: u32 = 524_301;
        for kind in 0..5 {
            let mut keys: Vec<_> = (0..COUNT)
                .map(|row| SortKey {
                    row,
                    prefix: 0,
                    primary: match kind {
                        0 => u64::from(row),
                        1 => u64::from(COUNT - row),
                        2 => u64::from(row % 3),
                        3 => 42,
                        _ => u64::from(row.wrapping_mul(2_654_435_761) % 15_529),
                    },
                })
                .collect();
            primary_sort(&mut keys, stop);
            assert!(keys.is_sorted_by_key(|k| k.primary));
            let mut seen = vec![false; COUNT as usize];
            for key in keys {
                assert!(!std::mem::replace(&mut seen[key.row as usize], true));
            }
        }
    }

    #[test]
    fn short_literals_keep_unicode_case_folding() {
        for query in [
            "s", "S", "k", "K", "r", "rs", "sk", "Rep", "AbA", "sys", "kEl", "RSK",
        ] {
            for case_sensitive in [true, false] {
                let opts = SearchOptions {
                    case_sensitive,
                    ..Default::default()
                };
                let actual = Matcher::new(query, &opts).unwrap();
                let expected = RegexBuilder::new(query)
                    .case_insensitive(!case_sensitive)
                    .build()
                    .unwrap();
                for text in [
                    "ſ",
                    "K",
                    "KS",
                    "ſK",
                    "Rſ",
                    "ſ.txt",
                    "Kelvin",
                    "대문자.S",
                    "sK",
                    "ree",
                    "RReP",
                    "RſK",
                    "ſyS",
                    "보고서aaba",
                    "Šł–한글",
                    "Šs",
                    "–k",
                ] {
                    assert_eq!(
                        actual.matches(text),
                        expected.is_match(text),
                        "{query} / {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn revisited_columns_keep_their_order_and_evict_the_least_recent() {
        let entries = (0..70_000_u32)
            .map(|row| Entry {
                name: format!("파일-{}", (row * 251) % 1024),
                parent: row % 4,
                size: Some(row as u64),
                created: None,
                modified: None,
                is_dir: false,
            })
            .collect();
        let folders = vec![
            r"C:\x".into(),
            r"c:\X".into(),
            r"C:\a".into(),
            r"C:\b".into(),
        ];
        let index = Arc::new(Index::from_parts(entries, folders));
        let engine = SearchEngine::new(index.clone());
        let mut options = SearchOptions {
            sort: SortField::Path,
            descending: false,
            ..Default::default()
        };
        let mut expected: Vec<_> = (0..index.len() as u32).collect();
        expected.sort_unstable_by(|&a, &b| {
            engine.compare(a as usize, b as usize, SortField::Path, false)
        });
        assert_eq!(engine.search("", &options).unwrap().rows, expected);
        let engine = SearchEngine::new(index);
        options.sort = SortField::Name;
        let names = engine.search("", &options).unwrap().rows;
        options.sort = SortField::Path;
        assert_eq!(engine.search("", &options).unwrap().rows, expected);
        options.sort = SortField::Name;
        assert_eq!(engine.search("", &options).unwrap().rows, names);
        options.sort = SortField::Modified;
        engine.search("", &options).unwrap();
        let cache = engine.sorted.lock().unwrap();
        assert_eq!(
            cache.iter().map(|order| order.field).collect::<Vec<_>>(),
            vec![SortField::Name, SortField::Modified]
        );
    }

    #[test]
    fn compact_sort_keys_match_comparator_for_collisions_and_extreme_values() {
        let entries = (0..4500usize)
            .map(|i| Entry {
                name: [
                    "ABCDEFGHIJKL1",
                    "abcdefghijkl2",
                    "İstanbul",
                    "i\u{307}Stanbul",
                    "K",
                    "k",
                    "한글 자료",
                    "A",
                    "a\0",
                    "ABC",
                ][i % 10]
                    .into(),
                parent: (i % 3) as u32,
                is_dir: i % 9 == 0,
                size: [
                    None,
                    Some(0),
                    Some(u64::from(u32::MAX - 3)),
                    Some(u64::from(u32::MAX - 2)),
                    Some(1_u64 << 32),
                    Some(u64::MAX - 1),
                    Some(u64::MAX),
                ][i % 7],
                created: [
                    None,
                    Some(i64::MIN),
                    Some(-(1_i64 << 32)),
                    Some(-1),
                    Some(i64::from(u32::MAX - 3)),
                    Some(i64::from(u32::MAX - 2)),
                    Some(i64::MAX),
                    Some(i64::MAX - 1),
                ][i % 8],
                modified: [Some(0), Some(1), Some(2), None][i % 4],
            })
            .collect();
        let mut folders = vec![r"C:\A".into(), r"C:\a".into(), r"C:\기타".into()];
        folders.extend((3..64).map(|i| format!(r"C:\folder{i}")));
        let engine = SearchEngine::new(Arc::new(Index::from_parts(entries, folders)));
        let mut few = [2, 0, 1];
        engine.sort_rows(&mut few, SortField::Path, false);
        assert_eq!(few, [0, 1, 2]);
        assert!(engine.folder_ranks.get().is_none());
        for field in [
            SortField::Name,
            SortField::Path,
            SortField::Size,
            SortField::Created,
            SortField::Modified,
        ] {
            for descending in [true, false] {
                let mut expected = (0..4500).rev().collect::<Vec<u32>>();
                let mut actual = expected.clone();
                expected.sort_unstable_by(|&a, &b| {
                    engine.compare(a as usize, b as usize, field, descending)
                });
                engine.sort_rows(&mut actual, field, descending);
                assert_eq!(actual, expected, "{field:?}, descending={descending}");
            }
        }
    }
    #[test]
    fn wildcard_supports_unicode_and_literal_braces() {
        let engine = engine();
        let options = SearchOptions {
            mode: SearchMode::Wildcard,
            ..Default::default()
        };
        assert_eq!(engine.search("*보고서*", &options).unwrap().rows.len(), 2);
        assert_eq!(
            engine.search("보고서_??.pdf", &options).unwrap().rows.len(),
            2
        );
        assert_eq!(engine.search("*{{변수}}*", &options).unwrap().rows, vec![2]);
        assert!(
            engine
                .search("보고서_?.pdf", &options)
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(engine.search("*.pdf", &options).unwrap().rows.len(), 2);
    }
    #[test]
    fn wildcard_suffix_preserves_unicode_case_folding_and_filename_boundaries() {
        let entries = ["file.K", "file.ſ", "file.K", "file.S", "other", "file.\nS"]
            .into_iter()
            .map(|name| Entry {
                name: name.into(),
                parent: 0,
                size: None,
                modified: None,
                created: None,
                is_dir: false,
            })
            .collect();
        let engine = SearchEngine::new(Arc::new(Index::from_parts(entries, vec![r"C:\K".into()])));
        for (glob, reference) in [
            ("*.k", r"\A.*\.k\z"),
            ("*file.?s", r"\A.*file\..s\z"),
            ("*s", r"\A.*s\z"),
            ("*k*", r"\A.*k.*\z"),
            (r"*\k", r"\A.*\\k\z"),
            ("*.s*", r"\A.*\.s.*\z"),
        ] {
            for match_path in [true, false] {
                for case_sensitive in [true, false] {
                    let options = SearchOptions {
                        mode: SearchMode::Wildcard,
                        match_path,
                        case_sensitive,
                        ..Default::default()
                    };
                    let expected = engine
                        .search(
                            &format!("(?s:{reference})"),
                            &SearchOptions {
                                mode: SearchMode::Regex,
                                ..options.clone()
                            },
                        )
                        .unwrap();
                    assert_eq!(
                        engine.search(glob, &options).unwrap().rows,
                        expected.rows,
                        "{glob}/{match_path}/{case_sensitive}"
                    );
                }
            }
        }
    }

    #[test]
    fn directory_literal_includes_matching_parents_and_names_with_separators() {
        let entries = (0..10_000)
            .map(|i| Entry {
                name: if i == 1 {
                    r"sub\자료\extra".into()
                } else {
                    "file".into()
                },
                parent: i % 2,
                size: None,
                modified: None,
                created: None,
                is_dir: false,
            })
            .collect();
        let engine = SearchEngine::new(Arc::new(Index::from_parts(
            entries,
            vec![r"C:\자료".into(), r"C:\Other".into()],
        )));
        let options = SearchOptions {
            match_path: true,
            ..Default::default()
        };
        let literal = engine.search(r"\자료\", &options).unwrap();
        let reference = engine
            .search(
                r"\\자료\\",
                &SearchOptions {
                    mode: SearchMode::Regex,
                    ..options
                },
            )
            .unwrap();
        assert_eq!(literal.rows.len(), 5001);
        assert_eq!(literal.rows, reference.rows);
    }
    #[test]
    fn regex_and_invalid_regex() {
        let engine = engine();
        let options = SearchOptions {
            mode: SearchMode::Regex,
            ..Default::default()
        };
        assert_eq!(
            engine
                .search(r"^보고서_\d{2}\.pdf$", &options)
                .unwrap()
                .rows,
            vec![1]
        );
        assert_eq!(
            engine.search(r"(?-i:PDF)$", &options).unwrap().rows,
            vec![0]
        );
        assert!(engine.search("[", &options).is_err());
    }
    #[test]
    fn plain_case_and_full_path_boundary() {
        let engine = engine();
        let mut options = SearchOptions::default();
        assert_eq!(engine.search("PDF", &options).unwrap().rows.len(), 2);
        options.case_sensitive = true;
        assert_eq!(engine.search("PDF", &options).unwrap().rows, vec![0]);
        options.match_path = true;
        assert_eq!(
            engine.search("자료\\보고서", &options).unwrap().rows.len(),
            2
        );
        assert_eq!(engine.search("\\", &options).unwrap().rows.len(), 4);
        options.match_path = false;
        assert!(engine.search("자료", &options).unwrap().rows.is_empty());
    }
    #[test]
    fn missing_metadata_always_last_and_folders_have_no_size() {
        let engine = engine();
        let mut options = SearchOptions {
            sort: SortField::Size,
            descending: false,
            ..Default::default()
        };
        assert_eq!(engine.search("", &options).unwrap().rows, vec![1, 0, 3, 2]);
        options.descending = true;
        assert_eq!(engine.search("", &options).unwrap().rows, vec![0, 1, 3, 2]);
        options.sort = SortField::Created;
        assert_eq!(engine.search("", &options).unwrap().rows, vec![1, 0, 3, 2]);
        options.sort = SortField::Modified;
        assert_eq!(engine.search("", &options).unwrap().rows, vec![0, 2, 3, 1]);
        options.kind = EntryKind::Folders;
        assert_eq!(engine.search("", &options).unwrap().rows, vec![3]);
    }
    #[test]
    fn path_search_can_span_separator_with_glob() {
        let engine = engine();
        let options = SearchOptions {
            mode: SearchMode::Wildcard,
            match_path: true,
            ..Default::default()
        };
        assert_eq!(
            engine
                .search("c:\\자료\\보고서_??.pdf", &options)
                .unwrap()
                .rows
                .len(),
            2
        );
        assert_eq!(
            engine.search("d:*{{변수}}*", &options).unwrap().rows,
            vec![2]
        );
    }

    #[test]
    fn broad_results_keep_the_same_order_after_sort_cache_warms() {
        let entries = (0..120_000)
            .map(|row| Entry {
                name: format!(
                    "{}_{:06}.txt",
                    if row % 20 == 0 { "Hit" } else { "other" },
                    119_999 - row
                ),
                parent: row % 3,
                size: Some(row as u64),
                created: None,
                modified: None,
                is_dir: false,
            })
            .collect();
        let engine = SearchEngine::new(Arc::new(Index {
            entries,
            folders: vec!["C:\\b".into(), "C:\\a".into(), "C:\\c".into()].into(),
            ..Default::default()
        }));
        for field in [SortField::Name, SortField::Path] {
            let mut options = SearchOptions {
                sort: field,
                descending: false,
                ..Default::default()
            };
            let direct = engine.search("hit", &options).unwrap().rows;
            assert_eq!(direct.len(), 6000);
            assert!(
                !engine
                    .sorted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.field == field)
            );
            engine.search("", &options).unwrap();
            assert!(
                engine
                    .sorted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.field == field)
            );
            assert_eq!(engine.search("hit", &options).unwrap().rows, direct);
            options.descending = true;
            assert_eq!(
                engine.search("hit", &options).unwrap().rows,
                direct.into_iter().rev().collect::<Vec<_>>()
            );
        }
    }
}
