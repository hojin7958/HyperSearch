//! Search grammar shared by the interactive list, index replacement and highlighter.
use super::SearchStop;
use super::{EntryKind, MatchScratch, Matcher, SearchMode, SearchOptions};
use crate::model::{EntryView, Index};
use chrono::{Local, NaiveDate, TimeZone};
use rayon::prelude::*;
use std::sync::{Arc, Mutex};

const INITIALS: &str = "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ";
pub(crate) fn korean(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c,'가'..='힣'|'ㄱ'..='ㅎ'|'\u{1100}'..='\u{1112}'))
}
fn initial(c: char) -> Option<u32> {
    if ('\u{1100}'..='\u{1112}').contains(&c) {
        Some(c as u32 - 0x1100)
    } else {
        INITIALS.chars().position(|x| x == c).map(|x| x as u32)
    }
}
fn initials(s: &str) -> bool {
    !s.is_empty() && !s.is_ascii() && s.chars().all(|c| initial(c).is_some())
}
fn initial_pattern(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let idx = initial(c).unwrap();
        let first = 0xac00 + idx * 588;
        // Include literal consonants and the decomposed leading consonant.
        let lead = char::from_u32(0x1100 + idx).unwrap();
        let compat = INITIALS.chars().nth(idx as usize).unwrap();
        let a = char::from_u32(first).unwrap();
        let z = char::from_u32(first + 587).unwrap();
        out.push_str(&format!("(?:[{a}-{z}{compat}]|{lead}[ᅡ-ᅵ]?[ᆨ-ᇂ]?)"));
    }
    out
}
pub(super) fn extended(s: &str, mode: SearchMode) -> bool {
    mode != SearchMode::Regex
        && (s.starts_with('-')
            || s.contains(['"', ':'])
            || s.chars().any(char::is_whitespace)
            || initials(s))
}
pub(crate) fn calendar(s: &str) -> bool {
    s.as_bytes()
        .windows(3)
        .any(|p| p.eq_ignore_ascii_case(b"dm:"))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Token {
    Literal(String),
    Initial(String),
    Glob(String),
    Filter(String, String),
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Term {
    exclude: bool,
    token: Token,
}
fn tokens(s: &str, mode: SearchMode) -> Vec<Term> {
    let mut out = vec![];
    let mut quoted = false;
    let mut start = None;
    let mut add = |word: &str| {
        let exclude = word.starts_with('-') && word.len() > 1;
        let word = if exclude { &word[1..] } else { word };
        let token = if let Some((op, val)) = word.split_once(':')
            && matches!(
                op.to_ascii_lowercase().as_str(),
                "in" | "type" | "size" | "dm" | "ext"
            ) {
            Token::Filter(op.to_ascii_lowercase(), val.replace('"', ""))
        } else if word.contains('"') {
            Token::Literal(word.replace('"', ""))
        } else if mode == SearchMode::Wildcard && word.contains(['*', '?']) {
            Token::Glob(word.into())
        } else if initials(word) {
            Token::Initial(word.into())
        } else {
            Token::Literal(word.into())
        };
        if !matches!(&token,Token::Literal(x) if x.is_empty()) {
            out.push(Term { exclude, token });
        }
    };
    for (at, c) in s.char_indices() {
        if c == '"' {
            quoted = !quoted;
        }
        if !quoted && c.is_whitespace() {
            if let Some(from) = start.take() {
                add(&s[from..at]);
            }
        } else if start.is_none() {
            start = Some(at);
        }
    }
    if let Some(from) = start {
        add(&s[from..]);
    }
    out
}
fn folder_path(s: &str, mode: SearchMode) -> Option<&str> {
    if mode != SearchMode::Plain {
        return None;
    }
    let s = s.trim();
    let path = s
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(s);
    (std::path::Path::new(path).is_absolute()
        && !path.contains(['"', '*', '?'])
        && !path.get(2..).is_some_and(|rest| rest.contains(':')))
    .then_some(path)
}

/// Reuse hits only if the new predicate implies every old constraint.
pub(super) fn narrows(old: &str, new: &str, mode: SearchMode) -> bool {
    // A longer path may refer to a different parent with entirely new rows.
    if folder_path(old, mode).is_some() || folder_path(new, mode).is_some() {
        return false;
    }
    if !extended(old, mode) {
        // A simple wildcard without * or ? is a whole-name match. A term in a
        // compound expression is a substring and can expand its result set.
        if mode == SearchMode::Wildcard && !old.contains(['*', '?']) {
            return false;
        }
        if !extended(new, mode) {
            return new.contains(old);
        }
    }
    let a = tokens(old, mode);
    let b = tokens(new, mode);
    a.iter().all(|p| {
        b.iter().any(|q| {
            if p == q {
                return true;
            }
            if p.exclude || q.exclude {
                return false;
            }
            match (&p.token, &q.token) {
                (Token::Literal(x), Token::Literal(y)) | (Token::Initial(x), Token::Initial(y)) => {
                    y.contains(x)
                }
                _ => false,
            }
        })
    })
}

// A short extension fits in one integer. Sort the small lookup once and
// preserve Unicode case folding for longer or non-ASCII extension filters.
#[derive(Default)]
pub(super) struct Extensions {
    ascii: Vec<u64>,
    other: Vec<String>,
}
impl Extensions {
    fn key(s: &str) -> Option<u64> {
        if s.is_empty() || s.len() > 8 || !s.is_ascii() {
            return None;
        }
        let mut bytes = [0; 8];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        bytes.make_ascii_lowercase();
        Some(u64::from_le_bytes(bytes))
    }
    pub(super) fn matches(&self, name: &str) -> bool {
        let Some((_, ext)) = name.rsplit_once('.') else {
            return false;
        };
        let normalized;
        let ext = if ext.is_ascii() {
            ext
        } else {
            normalized = ext.to_lowercase();
            &normalized
        };
        if let Some(key) = Self::key(ext) {
            self.ascii.binary_search(&key).is_ok()
        } else {
            !self.other.is_empty() && self.other.binary_search(&ext.to_lowercase()).is_ok()
        }
    }
}
#[derive(Clone)]
enum Filter {
    Ext(Matcher),
    Size(u64, u64),
    Modified(i64, i64),
    Folder(FolderScope),
}
#[derive(Clone)]
struct FolderScope {
    path: String,
    recursive: bool,
}
impl FolderScope {
    fn new(path: &str, recursive: bool) -> Self {
        Self {
            path: format!(
                "{}\\",
                path.replace('/', "\\")
                    .trim_end_matches('\\')
                    .to_lowercase()
            ),
            recursive,
        }
    }
    fn matches(&self, parent: &str) -> bool {
        if self.recursive {
            parent.starts_with(&self.path)
        } else {
            parent == self.path
        }
    }
}
fn bytes(value: &str) -> Option<u64> {
    let i = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let mult: u128 = match value[i..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" | "kib" => 1 << 10,
        "mb" | "mib" => 1 << 20,
        "gb" | "gib" => 1 << 30,
        "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    let s = &value[..i];
    let (whole, frac) = if let Some((a, b)) = s.split_once('.') {
        if b.is_empty() {
            return None;
        }
        (a, b)
    } else {
        (s, "")
    };
    let fraction = if frac.is_empty() {
        0
    } else {
        frac.parse::<u128>().ok()?.checked_mul(mult)? / 10u128.checked_pow(frac.len() as u32)?
    };
    u64::try_from(
        whole
            .parse::<u128>()
            .ok()?
            .checked_mul(mult)?
            .checked_add(fraction)?,
    )
    .ok()
}
fn size_filter(s: &str) -> Option<Filter> {
    let (a, b) = if let Some((a, b)) = s.split_once("..") {
        (bytes(a)?, bytes(b)?)
    } else if let Some(n) = s.strip_prefix(">=") {
        (bytes(n)?, u64::MAX)
    } else if let Some(n) = s.strip_prefix("<=") {
        (0, bytes(n)?)
    } else if let Some(n) = s.strip_prefix('>') {
        (bytes(n)?.checked_add(1)?, u64::MAX)
    } else if let Some(n) = s.strip_prefix('<') {
        (0, bytes(n)?.checked_sub(1)?)
    } else {
        let n = bytes(s.strip_prefix('=').unwrap_or(s))?;
        (n, n)
    };
    (a <= b).then_some(Filter::Size(a, b))
}
fn date_filter(value: &str) -> Option<Filter> {
    let today = Local::now().date_naive();
    let day = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    let (start, end) = if value.eq_ignore_ascii_case("today") {
        (today, today)
    } else if let Some(days) = value.strip_suffix(['d', 'D']) {
        let n = days.parse::<u64>().ok()?.checked_sub(1)?;
        (today.checked_sub_days(chrono::Days::new(n))?, today)
    } else if let Some((a, b)) = value.split_once("..") {
        (day(a)?, day(b)?)
    } else {
        let d = day(value)?;
        (d, d)
    };
    let midnight = |d: NaiveDate| {
        Local
            .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
            .earliest()
            .map(|t| t.timestamp())
    };
    (start <= end).then_some(Filter::Modified(
        midnight(start)?,
        midnight(end.succ_opt()?)?,
    ))
}
fn filter(op: &str, val: &str) -> Result<Filter, String> {
    let error = |reason: &str, sample: &str| format!("필터 오류 · {op} {reason} 예) {op}:{sample}");
    match op {
        "size" => size_filter(val).ok_or_else(|| {
            error(
                "크기와 단위, 범위 순서를 확인하세요.",
                ">10MB, size:1MB..10MB",
            )
        }),
        "dm" => date_filter(val).ok_or_else(|| {
            error(
                "올바른 날짜나 기간을 입력하세요.",
                "today, dm:7d, dm:2026-12-01..2026-12-19",
            )
        }),
        "in" => {
            if !std::path::Path::new(val).is_absolute() {
                return Err(error("폴더의 전체 경로를 입력하세요.", r#""C:\업무 자료""#));
            }
            Ok(Filter::Folder(FolderScope::new(val, true)))
        }
        "ext" | "type" => {
            let names = if op == "type" {
                match val.to_ascii_lowercase().as_str() {
                    "doc" => {
                        "doc,docx,docm,xls,xlsx,xlsm,ppt,pptx,pptm,pdf,hwp,hwpx,hwt,txt,csv,rtf,odt,ods,odp,md"
                    }
                    "image" => "jpg,jpeg,png,gif,webp,bmp,tif,tiff,ico,heic,heif,avif,svg,raw",
                    "video" => "mp4,mkv,avi,mov,wmv,webm,mpeg,mpg,m4v,flv,ts",
                    "audio" => "mp3,wav,aac,flac,ogg,m4a,wma,opus",
                    "archive" => "zip,rar,7z,tar,gz,xz,bz2,alz,egg",
                    _ => {
                        return Err(error(
                            "지원하는 파일 종류를 입력하세요.",
                            "doc, image, video, audio, archive",
                        ));
                    }
                }
            } else {
                val
            };
            let mut exts = Extensions::default();
            for x in names.split(',') {
                let ext = x.strip_prefix('.').unwrap_or(x);
                if ext.is_empty() || ext.contains(['.', '*', '?', ':', '\\', '/', ' ']) {
                    return Err(error("확장자는 쉼표로 구분하세요.", "pdf,xlsx"));
                }
                let normalized = ext.to_lowercase();
                if let Some(code) = Extensions::key(&normalized) {
                    exts.ascii.push(code)
                } else {
                    exts.other.push(normalized)
                }
            }
            exts.ascii.sort_unstable();
            exts.ascii.dedup();
            exts.other.sort_unstable();
            exts.other.dedup();
            Ok(Filter::Ext(Matcher::Extensions(Arc::new(exts))))
        }
        _ => unreachable!(),
    }
}
#[derive(Clone)]
pub(crate) struct Expression {
    filters: Vec<(bool, Filter)>,
    words: Vec<(bool, Matcher)>,
    pub(super) korean: bool,
    pub(super) anchor: Option<String>,
    anchor_index: Option<usize>,
    pub(crate) highlights: Vec<String>,
}
impl Expression {
    fn new(s: &str, mode: SearchMode, case_sensitive: bool) -> Result<Self, String> {
        let mut terms = tokens(s, mode);
        if terms.len() > 1 {
            let mut seen = std::collections::HashSet::new();
            terms.retain(|term| seen.insert(term.clone()));
        }
        let mut filters = Vec::new();
        let mut words = Vec::new();
        let mut highlights = Vec::new();
        let mut has_korean = false;
        let mut anchor = None;
        let mut options = SearchOptions {
            case_sensitive,
            ..Default::default()
        };
        for Term { exclude, token } in terms {
            let literal = matches!(token, Token::Literal(_));
            let (value, matcher_mode) = match token {
                Token::Filter(op, val) => {
                    filters.push((exclude, filter(&op, &val)?));
                    continue;
                }
                Token::Literal(t) => {
                    if !exclude {
                        has_korean |= korean(&t);
                        if t.len() >= 3
                            && anchor.as_ref().is_none_or(|a: &String| a.len() < t.len())
                        {
                            anchor = Some(t.clone());
                        }
                        highlights.push(regex::escape(&t));
                    }
                    (t, SearchMode::Plain)
                }
                Token::Glob(t) => {
                    if !exclude {
                        has_korean |= korean(&t);
                        highlights.extend(
                            t.split(['*', '?'])
                                .filter(|v| !v.is_empty())
                                .map(regex::escape),
                        )
                    }
                    (t, SearchMode::Wildcard)
                }
                Token::Initial(t) => {
                    let re = initial_pattern(&t);
                    if !exclude {
                        has_korean = true;
                        highlights.push(re.clone());
                    }
                    (re, SearchMode::Regex)
                }
            };
            options.mode = matcher_mode;
            words.push((
                exclude,
                Matcher::new(&value, &options)?,
                value.len(),
                literal,
            ));
        }
        filters.sort_by_key(|(_, f)| match f {
            Filter::Size(..) | Filter::Modified(..) => 0,
            Filter::Ext(_) => 1,
            Filter::Folder(_) => 2,
        });
        words.sort_by_key(|(neg, _, len, _)| (*neg, std::cmp::Reverse(*len)));
        highlights.sort_by_key(|v| std::cmp::Reverse(v.len()));
        // sort_by_key is stable. The first longest positive literal is also
        // the exact literal used to build the verified name-pool bitmap.
        let anchor_index = anchor.as_ref().and_then(|a| {
            words
                .iter()
                .position(|(neg, _, n, literal)| !*neg && *literal && *n == a.len())
        });
        highlights.dedup();
        Ok(Self {
            filters,
            words: words.into_iter().map(|(x, m, _, _)| (x, m)).collect(),
            korean: has_korean,
            anchor,
            anchor_index,
            highlights,
        })
    }
    pub(super) fn extension_only(&self) -> Option<&Matcher> {
        if let [(false, Filter::Ext(ext))] = &self.filters[..]
            && self.words.is_empty()
        {
            Some(ext)
        } else {
            None
        }
    }
    /// For a broad folder search, compare each public parent once instead
    /// of repeatedly expanding its ancestors for every descendant filename.
    pub(super) fn folder_mask(&self, index: &Index, stop: SearchStop<'_>) -> Option<Vec<u64>> {
        let scopes: Vec<_> = self
            .filters
            .iter()
            .filter_map(|(neg, f)| match f {
                Filter::Folder(dir) => Some((*neg, dir)),
                _ => None,
            })
            .collect();
        if scopes.is_empty() {
            return None;
        }
        let len = index.folders.len();
        Some(
            (0..len.div_ceil(64))
                .into_par_iter()
                .with_min_len(32)
                .map_init(
                    || MatchScratch::new(&Matcher::All),
                    |scratch, word| {
                        let mut mask = 0;
                        if !stop.stopped() {
                            for parent in word * 64..len.min(word * 64 + 64) {
                                let path = scratch.normalized_parent(index, parent as u32);
                                if scopes.iter().all(|(neg, dir)| dir.matches(path) != *neg) {
                                    mask |= 1 << (parent % 64);
                                }
                            }
                        }
                        mask
                    },
                )
                .collect(),
        )
    }
    pub(super) fn matches(
        &self,
        index: &Index,
        e: EntryView<'_>,
        opts: &SearchOptions,
        scratch: &mut MatchScratch,
        anchor_verified: bool,
        folders: Option<&[u64]>,
    ) -> bool {
        if let Some(bits) = folders
            && bits[e.parent as usize / 64] & (1 << (e.parent % 64)) == 0
        {
            return false;
        }
        if (opts.kind == EntryKind::Files && e.is_dir)
            || (opts.kind == EntryKind::Folders && !e.is_dir)
        {
            return false;
        }
        for (neg, f) in &self.filters {
            let hit = match f {
                Filter::Ext(list) => !e.is_dir && list.matches(e.name),
                Filter::Size(lo, hi) => {
                    !e.is_dir && e.size.is_some_and(|v| (*lo..=*hi).contains(&v))
                }
                Filter::Modified(lo, hi) => e.modified.is_some_and(|v| (*lo..*hi).contains(&v)),
                Filter::Folder(_) if folders.is_some() => continue,
                Filter::Folder(dir) => dir.matches(scratch.normalized_parent(index, e.parent)),
            };
            if hit == *neg {
                return false;
            }
        }
        let text = if opts.match_path && !self.words.is_empty() {
            scratch.set_parent(index, e.parent);
            scratch.path.push_str(e.name);
            &scratch.path
        } else {
            e.name
        };
        self.words.iter().enumerate().all(|(i, (exclude, word))| {
            (anchor_verified && self.anchor_index == Some(i)) || word.matches(text) != *exclude
        })
    }
}
pub(super) fn search_expression(
    s: &str,
    options: &SearchOptions,
) -> Result<Option<Arc<Expression>>, String> {
    if !options.match_path
        && let Some(path) = folder_path(s, options.mode)
    {
        let mut expr = Expression::new("", options.mode, options.case_sensitive)?;
        expr.filters
            .push((false, Filter::Folder(FolderScope::new(path, false))));
        return Ok(Some(Arc::new(expr)));
    }
    expression(s, options.mode, options.case_sensitive)
}

// The last expression can serve the search worker, refreshed index and paint
// without keeping any of their index snapshots alive.
pub(crate) fn expression(
    s: &str,
    mode: SearchMode,
    case: bool,
) -> Result<Option<Arc<Expression>>, String> {
    if !extended(s, mode) {
        return Ok(None);
    }
    type Last = (String, SearchMode, bool, Arc<Expression>);
    static COMPILED: Mutex<Option<Last>> = Mutex::new(None);
    let timed = calendar(s);
    if !timed
        && let Some((q, m, c, e)) = COMPILED.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
        && q == s
        && *m == mode
        && *c == case
    {
        return Ok(Some(e.clone()));
    }
    let e = Arc::new(Expression::new(s, mode, case)?);
    if !timed {
        *COMPILED.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((s.into(), mode, case, e.clone()));
    }
    Ok(Some(e))
}
