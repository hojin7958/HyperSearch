//! Foreground result history for the native virtual list.
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

#[derive(Clone, Copy, Default)]
pub(crate) struct SearchStop<'a>(Option<(&'a AtomicU64, u64)>);
impl<'a> SearchStop<'a> {
    pub(crate) fn new(latest: &'a AtomicU64, sequence: u64) -> Self {
        Self(Some((latest, sequence)))
    }
    pub(crate) fn stopped(self) -> bool {
        self.0
            .is_some_and(|(latest, expected)| latest.load(AtomicOrdering::Relaxed) != expected)
    }
    pub(super) fn opening(self) -> bool {
        matches!(self.0, Some((_, 0)))
    }
    pub(super) fn enabled(self) -> bool {
        self.0.is_some()
    }
    pub(crate) fn check(self) -> Result<(), String> {
        if self.stopped() {
            Err("검색 요청이 변경되었습니다.".into())
        } else {
            Ok(())
        }
    }
}

/// Only the prefix with known metadata changes direction. Unknown values
/// retain their tie order at the end in either direction.
struct RankedMask {
    words: Vec<u64>,
    // Number of hits preceding each group of eight words, including a sentinel.
    starts: Vec<u32>,
}
impl RankedMask {
    // For a narrow prefix, read only its matches in the physical (ascending)
    // column order. At higher densities a sequential name pool scan is faster.
    fn narrow_names(
        &self,
        ids: &[u32],
        engine: &SearchEngine,
        matcher: &Matcher,
        stop: SearchStop<'_>,
    ) -> Result<Vec<u32>, String> {
        const GROUP_WORDS: usize = 64;
        let rows = self
            .words
            .par_chunks(GROUP_WORDS)
            .enumerate()
            .map_init(
                || matcher.clone(),
                |probe, (group, words)| {
                    let mut hits = Vec::new();
                    for (offset, &word) in words.iter().enumerate() {
                        if stop.stopped() {
                            break;
                        }
                        let base = (group * GROUP_WORDS + offset) * 64;
                        let mut pending = word;
                        while pending != 0 {
                            let row = ids[base + pending.trailing_zeros() as usize];
                            pending &= pending - 1;
                            let (name, _, _) = engine.index.entries.name_parent_kind(row as usize);
                            if probe.matches(name) {
                                hits.push(row);
                            }
                        }
                    }
                    hits
                },
            )
            .flatten_iter()
            .collect();
        stop.check()?;
        Ok(rows)
    }
    fn before(&self, pos: usize) -> usize {
        let word = pos / 64;
        let start = word / 8;
        let partial = self.words.get(word).copied().unwrap_or(0) & ((1u64 << (pos % 64)) - 1);
        self.starts[start] as usize
            + self.words[start * 8..word]
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum::<usize>()
            + partial.count_ones() as usize
    }
    fn position(&self, rank: usize) -> usize {
        let block = self.starts.partition_point(|&n| n as usize <= rank) - 1;
        let mut skip = rank - self.starts[block] as usize;
        for (i, &word) in self.words[block * 8..].iter().enumerate() {
            let count = word.count_ones() as usize;
            if skip < count {
                let mut w = word;
                for _ in 0..skip {
                    w &= w - 1;
                }
                return (block * 8 + i) * 64 + w.trailing_zeros() as usize;
            }
            skip -= count;
        }
        unreachable!("rank outside result")
    }
    fn bytes(&self) -> usize {
        (self.words.capacity() * 8) + (self.starts.capacity() * 4)
    }
}
#[derive(Default, Clone)]
pub struct RowOrder {
    ids: Arc<Vec<u32>>,
    mask: Option<Arc<RankedMask>>,
    reversed: usize,
}
// A saved viewport may present an exact repeat without a worker round trip.
// No row storage is retained beyond the normal history/engine budget.
pub(crate) struct WeakOrder {
    ids: Weak<Vec<u32>>,
    mask: Option<Weak<RankedMask>>,
    reversed: usize,
}
impl WeakOrder {
    pub(crate) fn get(&self) -> Option<RowOrder> {
        Some(RowOrder {
            ids: self.ids.upgrade()?,
            mask: match &self.mask {
                Some(m) => Some(m.upgrade()?),
                None => None,
            },
            reversed: self.reversed,
        })
    }
}
impl From<Vec<u32>> for RowOrder {
    fn from(ids: Vec<u32>) -> Self {
        Self {
            ids: Arc::new(ids),
            mask: None,
            reversed: 0,
        }
    }
}
impl RowOrder {
    pub(crate) fn weak(&self) -> WeakOrder {
        WeakOrder {
            ids: Arc::downgrade(&self.ids),
            mask: self.mask.as_ref().map(Arc::downgrade),
            reversed: self.reversed,
        }
    }

    pub(super) fn sorted(order: &SortedRows, descending: bool) -> Self {
        Self {
            ids: order.ids.clone(),
            mask: None,
            reversed: if descending { order.known } else { 0 },
        }
    }
    pub fn len(&self) -> usize {
        self.mask
            .as_ref()
            .map_or(self.ids.len(), |m| *m.starts.last().unwrap() as usize)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, pos: usize) -> Option<&u32> {
        if pos >= self.len() {
            return None;
        }
        let rank = if pos < self.reversed {
            self.reversed - 1 - pos
        } else {
            pos
        };
        self.ids
            .get(self.mask.as_ref().map_or(rank, |m| m.position(rank)))
    }
    pub fn iter(&self) -> impl Iterator<Item = &u32> {
        self.iter_from(0)
    }
    pub(crate) fn iter_from(&self, start: usize) -> impl Iterator<Item = &u32> {
        let physical = |rank| self.mask.as_ref().map_or(rank, |m| m.position(rank));
        let reverse_end = if start < self.reversed {
            physical(self.reversed - start - 1) + 1
        } else {
            0
        };
        let next = start.max(self.reversed);
        let forward_start = if next == 0 {
            0
        } else if next >= self.len() {
            self.ids.len()
        } else {
            physical(next)
        };
        let selected = move |i: usize| {
            self.mask
                .as_ref()
                .is_none_or(|m| m.words[i / 64] & (1 << (i % 64)) != 0)
        };
        self.ids[..reverse_end]
            .iter()
            .enumerate()
            .rev()
            .filter_map(move |(i, r)| selected(i).then_some(r))
            .chain(
                self.ids[forward_start..]
                    .iter()
                    .enumerate()
                    .filter_map(move |(i, r)| selected(forward_start + i).then_some(r)),
            )
    }

    pub(super) fn filtered(
        order: &SortedRows,
        included: &[u64],
        descending: bool,
        stop: SearchStop<'_>,
    ) -> Result<(Self, usize), String> {
        let words: Vec<u64> = order
            .ids
            .par_chunks(64)
            .with_min_len(128)
            .map(|chunk| {
                if stop.stopped() {
                    return 0;
                }
                let mut word = 0u64;
                for (bit, &row) in chunk.iter().enumerate() {
                    word |= ((included[row as usize / 64] >> (row % 64)) & 1) << bit;
                }
                word
            })
            .collect();
        stop.check()?;
        let mut starts = Vec::with_capacity(words.len().div_ceil(8) + 1);
        let mut total = 0;
        for group in words.chunks(8) {
            starts.push(total);
            total += group.iter().map(|w| w.count_ones()).sum::<u32>();
        }
        starts.push(total);
        let mask = Arc::new(RankedMask { words, starts });
        let known = mask.before(order.known);
        Ok((
            Self {
                ids: order.ids.clone(),
                mask: Some(mask),
                reversed: if descending { known } else { 0 },
            },
            known,
        ))
    }
    pub(crate) fn binary_search_by(
        &self,
        mut compare: impl FnMut(&u32) -> Ordering,
    ) -> Result<usize, usize> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match compare(&self[mid]) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }
}
impl std::ops::Index<usize> for RowOrder {
    type Output = u32;
    fn index(&self, pos: usize) -> &u32 {
        self.get(pos).expect("result row")
    }
}

fn full_order(query: &str, options: &SearchOptions) -> bool {
    options.kind == EntryKind::All
        && (query.is_empty()
            || (options.mode == SearchMode::Wildcard && query.bytes().all(|b| b == b'*')))
}

struct CachedQuery {
    query: String,
    options: SearchOptions,
    rows: RowOrder,
    known: usize,
    membership: Vec<u64>,
}
impl CachedQuery {
    fn bytes(&self) -> usize {
        self.rows.mask.as_ref().map_or(0, |m| m.bytes())
            + self.membership.capacity() * size_of::<u64>()
            + self.query.capacity()
            + size_of::<Self>()
    }
    fn order(&self, descending: bool) -> RowOrder {
        RowOrder {
            ids: self.rows.ids.clone(),
            mask: self.rows.mask.clone(),
            reversed: if self.options.descending == descending {
                self.rows.reversed
            } else {
                self.known - self.rows.reversed
            },
        }
    }
}
// 64 MiB in total. Reserve 8 MiB for previous viewports, 4 MiB for
// the current page (48 x 32 KiB) plus the 8-line scratch DIB and 2 MiB
// for the optional filename-only Korean row index.
const HISTORY_BYTES: usize = 50 * 1024 * 1024;
#[derive(Default)]
pub(crate) struct InteractiveSearch {
    engine: Weak<SearchEngine>,
    recent: VecDeque<CachedQuery>,
}
impl InteractiveSearch {
    pub(crate) fn search(
        &mut self,
        engine: &Arc<SearchEngine>,
        query: &str,
        options: &SearchOptions,
        stop: SearchStop<'_>,
    ) -> Result<(RowOrder, f64), String> {
        let start = Instant::now();
        stop.check()?;
        if !self.engine.ptr_eq(&Arc::downgrade(engine)) {
            *self = Self {
                engine: Arc::downgrade(engine),
                ..Default::default()
            };
        }
        // A column's original full order can outlive the engine's two most
        // recent columns. Promote its shared IDs when revisiting that column.
        if self
            .recent
            .back()
            .is_some_and(|q| q.options.sort != options.sort)
            && let Some(q) = self
                .recent
                .iter()
                .rev()
                .find(|q| q.options.sort == options.sort && full_order(&q.query, &q.options))
        {
            let mut orders = engine.sorted.lock().unwrap_or_else(|e| e.into_inner());
            if !orders.iter().any(|o| o.field == options.sort) {
                engine.reserve_order(&mut orders);
                orders.push(SortedRows {
                    field: options.sort,
                    ids: q.rows.ids.clone(),
                    known: q.known,
                });
            }
        }
        if let Some(i) = self.recent.iter().position(|p| {
            p.query == query
                && !query::calendar(query)
                && same_predicate_options(&p.options, options)
                && p.options.sort == options.sort
        }) {
            let hit = self.recent.remove(i).unwrap();
            let rows = hit.order(options.descending);
            self.recent.push_back(hit);
            return Ok((rows, start.elapsed().as_secs_f64() * 1000.));
        }
        let (rows, known, membership) = if full_order(query, options) {
            let mut orders = engine.sorted.lock().unwrap_or_else(|e| e.into_inner());
            let sorted = engine.sorted_rows(&mut orders, options.sort, stop)?;
            (
                RowOrder::sorted(sorted, options.descending),
                sorted.known,
                Vec::new(),
            )
        } else {
            let prior = self
                .recent
                .iter()
                .rev()
                .filter(|p| {
                    !p.query.is_empty()
                        && !full_order(&p.query, &p.options)
                        && same_predicate_options(&p.options, options)
                        && narrows_query(&p.query, query, options.mode)
                })
                .min_by_key(|p| p.rows.len());
            let sparse = prior.filter(|p| p.membership.is_empty());
            let dense = prior.filter(|p| !p.membership.is_empty());
            let mut opts = options.clone();
            // Search candidate IDs in physical storage order. A stored reversed
            // prefix is only a view; its underlying array has the opposite order.
            let ordered = sparse.is_some_and(|p| p.options.sort == options.sort);
            if let Some(p) = sparse.filter(|_| ordered) {
                opts.descending = p.options.descending ^ (p.rows.reversed != 0);
            }
            let output = if let Some(previous) = prior.filter(|p| p.query == query) {
                // Only the sort column changed. Matching regexes and paths again
                // can cost much more than sorting the already verified hits.
                let hits = if previous.membership.is_empty() {
                    Hits::Rows(previous.rows.ids.as_ref().clone())
                } else {
                    Hits::Mask {
                        words: previous.membership.clone(),
                        len: previous.rows.len(),
                    }
                };
                engine.order_hits(hits, &opts, 0, start, stop, true)?
            } else if let Some(p) = dense
                && p.options.sort == options.sort
                && options.mode == SearchMode::Plain
                && !query::extended(query, options.mode)
                && !options.match_path
                && p.rows.len() <= (engine.index.len() / 12).min(3 * MAX_CANDIDATES)
                && let Some(mask) = p.rows.mask.as_ref()
            {
                let matcher = Matcher::new(query, options)?;
                let rows = mask.narrow_names(&p.rows.ids, engine, &matcher, stop)?;
                if rows.len() > MAX_CANDIDATES {
                    // Preserve a compact projection when most candidates survived.
                    engine.order_hits(Hits::Rows(rows), options, p.rows.len(), start, stop, true)?
                } else {
                    opts.descending = false;
                    SearchOutput::Flat(SearchResult {
                        rows,
                        scanned_rows: p.rows.len(),
                        elapsed_ms: start.elapsed().as_secs_f64() * 1000.,
                    })
                }
            } else {
                engine.search_interruptible(
                    query,
                    &opts,
                    sparse.map(|p| p.rows.ids.as_slice()),
                    ordered,
                    dense.map(|p| p.membership.as_slice()),
                    stop,
                    true,
                )?
            };
            match output {
                SearchOutput::Ranked {
                    rows,
                    known,
                    membership,
                } => (rows, known, membership),
                SearchOutput::Flat(result) => {
                    stop.check()?;
                    let known = match options.sort {
                        SortField::Name | SortField::Path => result.rows.len(),
                        field => result.rows.partition_point(|&r| {
                            super::known(engine.index.entry(r as usize), field)
                        }),
                    };
                    let mut membership = Vec::new();
                    if result.rows.len() > MAX_CANDIDATES {
                        membership.resize(engine.index.len().div_ceil(64), 0u64);
                        for chunk in result.rows.chunks(8192) {
                            stop.check()?;
                            for &r in chunk {
                                membership[r as usize / 64] |= 1u64 << (r % 64);
                            }
                        }
                    }
                    (
                        RowOrder {
                            ids: Arc::new(result.rows),
                            mask: None,
                            reversed: if opts.descending != options.descending {
                                known
                            } else {
                                0
                            },
                        },
                        known,
                        membership,
                    )
                }
            }
        };
        stop.check()?;
        let entry = CachedQuery {
            query: query.into(),
            options: options.clone(),
            rows: rows.clone(),
            known,
            membership,
        };
        if !query::calendar(query) {
            self.recent.push_back(entry);
        }
        while !self.recent.is_empty()
            && (self.recent.len() > 64 || self.retained_bytes() > HISTORY_BYTES)
        {
            self.recent.pop_front();
        }
        Ok((rows, start.elapsed().as_secs_f64() * 1000.))
    }
    fn retained_bytes(&self) -> usize {
        let mut total = 0;
        for (i, q) in self.recent.iter().enumerate() {
            total += q.bytes();
            if !self
                .recent
                .iter()
                .take(i)
                .any(|p| Arc::ptr_eq(&p.rows.ids, &q.rows.ids))
            {
                total += q.rows.ids.capacity() * size_of::<u32>();
            }
        }
        // The engine can retain an alternate sort even after the corresponding
        // query has been evicted. Charge only allocations not already counted.
        if let Some(engine) = self.engine.upgrade() {
            let orders = engine.sorted.lock().unwrap_or_else(|e| e.into_inner());
            for order in orders.iter() {
                if !self
                    .recent
                    .iter()
                    .any(|p| Arc::ptr_eq(&p.rows.ids, &order.ids))
                {
                    total += order.ids.capacity() * size_of::<u32>();
                }
            }
            if let Some(ranks) = engine.folder_ranks.get() {
                total += ranks.capacity() * size_of::<u32>();
            }
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Entry, Index};

    #[test]
    fn revisiting_an_old_column_shares_both_the_order_and_its_cache_charge() {
        let engine = Arc::new(SearchEngine::new(Arc::new(Index::from_parts(
            (0..1200)
                .map(|i| Entry {
                    name: format!("report-{i}"),
                    parent: 0,
                    is_dir: false,
                    size: Some(i),
                    created: None,
                    modified: None,
                })
                .collect(),
            vec![r"C:\work".into()],
        ))));
        let mut history = InteractiveSearch::default();
        let stop = SearchStop::default();
        let original = SearchOptions::default();
        let (first, _) = history.search(&engine, "", &original, stop).unwrap();
        for sort in [SortField::Name, SortField::Size] {
            let opts = SearchOptions {
                sort,
                ..Default::default()
            };
            history.search(&engine, "", &opts, stop).unwrap();
        }
        assert!(
            !engine
                .sorted
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.field == original.sort)
        );
        let (last, _) = history.search(&engine, "", &original, stop).unwrap();
        assert!(Arc::ptr_eq(&first.ids, &last.ids));
        assert!(
            engine
                .sorted
                .lock()
                .unwrap()
                .iter()
                .any(|s| Arc::ptr_eq(&s.ids, &last.ids))
        );
        let overhead: usize = history.recent.iter().map(CachedQuery::bytes).sum();
        assert_eq!(
            history.retained_bytes(),
            3 * 1200 * size_of::<u32>() + overhead
        );
        history.recent.clear();
        assert_eq!(history.retained_bytes(), 2 * 1200 * size_of::<u32>());
    }

    #[test]
    fn ranked_prefix_filters_set_bits_and_preserves_missing_dates() {
        // "fi" has just over 65,536 hits, fewer than one in twelve rows.
        // "fil" still needs a dense projection, while "fin" fits in a vector.
        let index = Index::from_parts(
            (0..884_003u32)
                .map(|i| Entry {
                    name: if i % 13 != 0 {
                        "misc"
                    } else if i % 61 == 0 {
                        "Finished"
                    } else {
                        "File"
                    }
                    .into(),
                    parent: 0,
                    is_dir: false,
                    size: None,
                    created: None,
                    modified: (i % 7 != 0).then_some(i as i64),
                })
                .collect(),
            vec![r"C:\data".into()],
        );
        let engine = Arc::new(SearchEngine::new(Arc::new(index)));
        let mut history = InteractiveSearch::default();
        let stop = SearchStop::default();
        let opts = SearchOptions::default();
        let all = history.search(&engine, "", &opts, stop).unwrap().0;
        let glob = SearchOptions {
            mode: SearchMode::Wildcard,
            ..opts.clone()
        };
        let star = history.search(&engine, "***", &glob, stop).unwrap().0;
        assert!(Arc::ptr_eq(&all.ids, &star.ids));
        assert!(star.mask.is_none());
        for query in ["fi", "fil", "fin", "file", "fi", "finished"] {
            for descending in [true, false] {
                let options = SearchOptions {
                    descending,
                    ..opts.clone()
                };
                let (rows, _) = history.search(&engine, query, &options, stop).unwrap();
                let expected = engine.search(query, &options).unwrap().rows;
                assert!(rows.iter().copied().eq(expected), "{query} / {descending}");
                assert_eq!(rows.mask.is_some(), rows.len() > MAX_CANDIDATES);
                if rows.mask.is_some() {
                    assert!(Arc::ptr_eq(&all.ids, &rows.ids));
                }
            }
        }
    }

    #[test]
    fn history_preserves_full_order_and_drops_superseded_generations() {
        let index = Index::from_parts(
            (0..160_013u32)
                .map(|i| Entry {
                    name: format!(
                        "{}-{}.{}",
                        if i % 3 == 0 { "보고서" } else { "Report" },
                        i % 193,
                        if i % 4 == 0 { "pdf" } else { "txt" }
                    ),
                    parent: i % 2,
                    is_dir: i % 29 == 0,
                    size: (i % 7 != 0).then_some((i % 53) as u64),
                    created: (i % 9 != 0).then_some(i as i64),
                    modified: (i % 13 != 0).then_some((i % 97) as i64),
                })
                .collect(),
            vec![r"C:\a".into(), r"C:\b".into()],
        );
        let a = Arc::new(SearchEngine::new(Arc::new(index)));
        let mut history = InteractiveSearch::default();
        let latest = AtomicU64::new(3);
        for sort in [
            SortField::Modified,
            SortField::Created,
            SortField::Name,
            SortField::Size,
            SortField::Path,
        ] {
            for (q, mode, path) in [
                ("", SearchMode::Plain, false),
                ("r", SearchMode::Plain, false),
                ("re", SearchMode::Plain, false),
                ("rep", SearchMode::Plain, false),
                ("re", SearchMode::Plain, false),
                ("ㅂ", SearchMode::Plain, false),
                ("보", SearchMode::Plain, false),
                ("보고서", SearchMode::Plain, false),
                ("*.pdf", SearchMode::Wildcard, false),
                ("report|보고서", SearchMode::Regex, false),
                (r"C:\a", SearchMode::Plain, true),
            ] {
                for descending in [true, false] {
                    let opts = SearchOptions {
                        sort,
                        descending,
                        mode,
                        match_path: path,
                        ..Default::default()
                    };
                    let (rows, _) = history
                        .search(&a, q, &opts, SearchStop::new(&latest, 3))
                        .unwrap();
                    let expected = a.search(q, &opts).unwrap().rows;
                    assert_eq!(rows.len(), expected.len());
                    assert!(
                        rows.iter().copied().eq(expected.iter().copied()),
                        "{q}/{sort:?}/{descending}"
                    );
                    for i in [
                        0,
                        1,
                        63,
                        64,
                        511,
                        512,
                        rows.len() / 2,
                        rows.len().saturating_sub(1),
                        rows.len(),
                    ] {
                        assert_eq!(rows.get(i), expected.get(i));
                        assert!(
                            rows.iter_from(i)
                                .take(5)
                                .eq(expected.iter().skip(i).take(5))
                        );
                    }
                }
            }
        }
        assert!(history.retained_bytes() <= HISTORY_BYTES);
        assert!(
            history
                .search(
                    &a,
                    "old",
                    &SearchOptions::default(),
                    SearchStop::new(&latest, 2)
                )
                .is_err()
        );
        let b = Arc::new(SearchEngine::new(Arc::new(Index::default())));
        let (rows, _) = history
            .search(
                &b,
                "r",
                &SearchOptions::default(),
                SearchStop::new(&latest, 3),
            )
            .unwrap();
        assert!(rows.is_empty());
        assert_eq!(history.recent.len(), 1);
    }
}

#[test]
#[ignore = "compare every ordered row with a fixed local C: snapshot and optional baseline signatures"]
fn fixed_snapshot_interactive_order() {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let path = std::env::var_os("HYPERFINDER_PROFILE_CACHE").expect("fixed C: cache");
    let index = crate::cache::load(std::path::Path::new(&path), &[r"C:\".into()]).unwrap();
    let engine = Arc::new(SearchEngine::new(Arc::new(index)));
    let mut session = InteractiveSearch::default();
    let latest = AtomicU64::new(1);
    let mut signatures = String::new();
    for sort in [
        SortField::Name,
        SortField::Path,
        SortField::Size,
        SortField::Created,
        SortField::Modified,
    ] {
        for (q, mode, match_path) in [
            ("", SearchMode::Plain, false),
            ("r", SearchMode::Plain, false),
            ("re", SearchMode::Plain, false),
            ("report", SearchMode::Plain, false),
            ("s", SearchMode::Plain, false),
            ("k", SearchMode::Plain, false),
            ("보고서", SearchMode::Plain, false),
            (r"\windows\system32\", SearchMode::Plain, true),
            ("*.pdf", SearchMode::Wildcard, false),
            ("*test*", SearchMode::Wildcard, false),
            (r"*\system32\*.dll", SearchMode::Wildcard, true),
            (r"\.(pdf|xlsx|docx)$", SearchMode::Regex, false),
        ] {
            for descending in [true, false] {
                let opts = SearchOptions {
                    sort,
                    mode,
                    match_path,
                    descending,
                    ..Default::default()
                };
                let (rows, _) = session
                    .search(&engine, q, &opts, SearchStop::new(&latest, 1))
                    .unwrap();
                let expected = engine.search(q, &opts).unwrap().rows;
                assert!(
                    rows.iter().copied().eq(expected.iter().copied()),
                    "{sort:?}/{q}/{descending}"
                );
                let mut hash = DefaultHasher::new();
                expected.hash(&mut hash);
                signatures += &format!(
                    "{sort:?} {mode:?} {q:?} {descending} {} {:016x}\n",
                    rows.len(),
                    hash.finish()
                );
            }
        }
    }
    if let Some(path) = std::env::var_os("HYPERFINDER_BASELINE_SIGNATURES") {
        assert_eq!(
            signatures.trim(),
            std::fs::read_to_string(path)
                .unwrap()
                .trim_start_matches('\u{feff}')
                .replace("\r\n", "\n")
                .trim()
        );
    }
}
