//! A single compiled highlighter. Only visible cells ask for UTF-16 spans.
use crate::engine::SearchMode;
use regex::{Regex, RegexBuilder};
use std::ops::Range;

#[derive(Default)]
pub struct Highlighter(Vec<Regex>);
impl Highlighter {
    pub fn cell_spans(
        &self,
        name: &str,
        parent: &str,
        match_path: bool,
        column: usize,
    ) -> Vec<Range<usize>> {
        let [name, parent] = self.row_spans(name, parent, match_path);
        if column == 0 { name } else { parent }
    }
    pub fn row_spans(&self, name: &str, parent: &str, match_path: bool) -> [Vec<Range<usize>>; 2] {
        if self.0.is_empty() {
            return Default::default();
        }
        if !match_path {
            return [self.spans(name), Vec::new()];
        }
        let separator = if parent.ends_with('\\') { "" } else { "\\" };
        let path = format!("{parent}{separator}{name}");
        let parent_len = parent.encode_utf16().count();
        let name_start = parent_len + separator.len();
        let mut name_spans = Vec::new();
        let mut parent_spans = Vec::new();
        for span in self.spans(&path) {
            if span.start < parent_len {
                parent_spans.push(span.start..span.end.min(parent_len));
            }
            if span.end > name_start {
                name_spans.push(span.start.saturating_sub(name_start)..span.end - name_start);
            }
        }
        [name_spans, parent_spans]
    }
    pub fn new(query: &str, mode: SearchMode, case_sensitive: bool) -> Self {
        let patterns = match crate::engine::query::expression(query, mode, case_sensitive) {
            Ok(Some(expr)) => expr.highlights.clone(),
            Ok(None) => vec![match mode {
                SearchMode::Regex => query.to_owned(),
                SearchMode::Plain => regex::escape(query),
                SearchMode::Wildcard => query
                    .split(['*', '?'])
                    .filter(|s| !s.is_empty())
                    .map(regex::escape)
                    .collect::<Vec<_>>()
                    .join("|"),
            }],
            Err(_) => return Self::default(),
        };
        let limit = 8 * 1024 * 1024 / patterns.len().max(1);
        Self(
            patterns
                .iter()
                .filter(|s| !s.is_empty())
                .filter_map(|s| {
                    RegexBuilder::new(s)
                        .case_insensitive(!case_sensitive)
                        .size_limit(limit)
                        .build()
                        .ok()
                })
                .collect(),
        )
    }
    pub fn spans(&self, text: &str) -> Vec<Range<usize>> {
        // Find terms independently so one match cannot hide the overlapping
        // end of another. Keep adjacent regex matches as separate spans.
        let mut spans = Vec::new();
        for regex in &self.0 {
            let mut previous_byte = 0;
            let mut previous_utf16 = 0;
            for m in regex.find_iter(text).filter(|m| !m.is_empty()) {
                let start = previous_utf16 + text[previous_byte..m.start()].encode_utf16().count();
                previous_byte = m.end();
                previous_utf16 = start + m.as_str().encode_utf16().count();
                spans.push(start..previous_utf16);
            }
        }
        if self.0.len() > 1 {
            spans.sort_unstable_by_key(|s| s.start);
            spans.dedup_by(|b, a| {
                if b.start >= a.end {
                    return false;
                }
                a.end = a.end.max(b.end);
                true
            });
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn korean_wildcard_highlights_literals_without_coloring_entire_filename() {
        let h = Highlighter::new("*보고서*.pdf", SearchMode::Wildcard, false);
        assert_eq!(h.spans("📄월간보고서.PDF"), vec![4..7, 7..11]);
        assert!(
            Highlighter::new("***?", SearchMode::Wildcard, false)
                .spans("file")
                .is_empty()
        );
    }
    #[test]
    fn regex_case_and_repeated_matches_keep_utf16_boundaries() {
        let h = Highlighter::new("보고서|\\d+", SearchMode::Regex, false);
        assert_eq!(h.spans("😀보고서12보고서"), vec![2..5, 5..7, 7..10]);
        assert_eq!(
            Highlighter::new("a", SearchMode::Plain, false).spans("Aa"),
            vec![0..1, 1..2]
        );
        assert_eq!(
            Highlighter::new("a", SearchMode::Plain, true).spans("Aa"),
            vec![1..2]
        );
        assert!(
            Highlighter::new("[", SearchMode::Regex, false)
                .spans("file")
                .is_empty()
        );
        assert!(
            Highlighter::new("^", SearchMode::Regex, false)
                .spans("file")
                .is_empty()
        );
    }
    #[test]
    fn full_path_query_can_highlight_across_columns_and_drive_root_separator() {
        let h = Highlighter::new(r"보고서\월간", SearchMode::Plain, false);
        assert_eq!(h.cell_spans("월간.pdf", r"C:\보고서", true, 0), vec![0..2]);
        assert_eq!(h.cell_spans("월간.pdf", r"C:\보고서", true, 1), vec![3..6]);
        let h = Highlighter::new(r"C:\월간", SearchMode::Plain, false);
        assert_eq!(h.cell_spans("월간.pdf", "C:\\", true, 0), vec![0..2]);
    }
}
