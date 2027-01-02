use chrono::{Local, TimeZone};
use quickfind::{
    engine::{EntryKind, SearchEngine, SearchMode, SearchOptions, SearchSession},
    highlight::Highlighter,
    model::{Entry, Index},
};
use std::sync::Arc;

fn engine() -> Arc<SearchEngine> {
    let day = Local
        .with_ymd_and_hms(2026, 12, 1, 0, 0, 0)
        .unwrap()
        .timestamp();
    let now = Local::now().timestamp();
    let records = [
        ("2026 월간 보고서.PDF", 0, Some(1 << 20), Some(day), false),
        (
            "보고서 2026 임시.xlsx",
            1,
            Some(10 << 20),
            Some(day + 86399),
            false,
        ),
        ("보고서.pdf", 2, Some(12 << 20), Some(day + 86400), false),
        ("보건소 문서.hwpx", 0, Some(0), Some(now), false),
        ("ㅂㄱㅅ.txt", 0, None, None, false),
        ("개인사진.JpG", 0, Some(11 << 20), None, false),
        ("동영상.MP4", 1, Some(120 << 20), None, false),
        ("보고서 2026", 1, None, None, true),
        ("-임시", 2, Some(512), None, false),
        ("보고서.csv", 0, Some(512), None, false),
    ];
    Arc::new(SearchEngine::new(Arc::new(Index {
        folders: vec![
            r"C:\업무 자료".into(),
            r"C:\업무 자료\월간".into(),
            r"C:\업무 자료2".into(),
        ]
        .into(),
        entries: records
            .into_iter()
            .map(|(name, parent, size, modified, is_dir)| Entry {
                name: name.into(),
                parent,
                size,
                modified,
                is_dir,
                created: None,
            })
            .collect(),
        ..Default::default()
    })))
}
fn ids(engine: &SearchEngine, s: &str, o: &SearchOptions) -> Vec<u32> {
    let mut r = engine.search(s, o).unwrap().rows;
    r.sort_unstable();
    r
}
#[test]
fn pasted_folder_lists_immediate_children_even_after_an_empty_prefix() {
    let e = engine();
    let o = SearchOptions::default();
    let mut session = SearchSession::default();
    for (q, expected) in [
        (r"C:\업무 자", vec![]),
        (r"C:\업무 자료", vec![0, 3, 4, 5, 9]),
        (r"C:\업무 자료\월간", vec![1, 6, 7]),
        (r#""c:/업무 자료/월간/""#, vec![1, 6, 7]),
        (r"C:\업무 자료2\", vec![2, 8]),
    ] {
        let mut rows = session.search(&e, q, &o).unwrap().rows;
        rows.sort_unstable();
        assert_eq!(rows, expected, "{q}");
    }
}
#[test]
fn words_phrases_initials_filters_and_paths() {
    let e = engine();
    let o = SearchOptions::default();
    for (q, want) in [
        ("보고서 2026", vec![0, 1, 7]),
        ("2026 보고서 -임시", vec![0, 7]),
        (r#""보고서 2026""#, vec![1, 7]),
        ("ㅂㄱㅅ", vec![0, 1, 2, 3, 4, 7, 9]),
        (r#""ㅂㄱㅅ""#, vec![4]),
        (r#""-임시""#, vec![8]),
        ("ㅂㄱㅅ 2026", vec![0, 1, 7]),
        ("ext:pdf,xlsx", vec![0, 1, 2]),
        ("ext:.PDF 보고서", vec![0, 2]),
        ("type:doc -ext:pdf", vec![1, 3, 4, 9]),
        ("type:image", vec![5]),
        ("type:video", vec![6]),
        ("size:1MB..10MB", vec![0, 1]),
        ("size:>100MB", vec![6]),
        ("size:>=10.5MB", vec![2, 5, 6]),
        ("dm:2026-12-01..2026-12-01", vec![0, 1]),
        ("dm:today 보건소", vec![3]),
        ("dm:7d 보건소", vec![3]),
        (r#"in:"c:\업무 자료" 보고서"#, vec![0, 1, 7]),
        (r#"in:"C:\업무 자료" -임시 type:doc 2026"#, vec![0]),
    ] {
        assert_eq!(ids(&e, q, &o), want, "{q}");
    }
    assert_eq!(
        ids(
            &e,
            "업무 보고서",
            &SearchOptions {
                match_path: true,
                ..o.clone()
            }
        ),
        [0, 1, 2, 7]
    );
    assert_eq!(
        ids(
            &e,
            "ㅂㄱㅅ",
            &SearchOptions {
                kind: EntryKind::Folders,
                ..o.clone()
            }
        ),
        [7]
    );
    assert_eq!(
        ids(
            &e,
            "*.pdf 2026",
            &SearchOptions {
                mode: SearchMode::Wildcard,
                ..o.clone()
            }
        ),
        [0]
    );
    assert_eq!(
        ids(
            &e,
            r"^보고서 2026$",
            &SearchOptions {
                mode: SearchMode::Regex,
                ..o.clone()
            }
        ),
        [7]
    );
    assert_eq!(
        ids(
            &e,
            r"ext:pdf",
            &SearchOptions {
                mode: SearchMode::Regex,
                ..o
            }
        ),
        Vec::<u32>::new()
    );
}
#[test]
fn bad_filters_report_examples_and_never_reuse_an_old_result() {
    let e = engine();
    for q in [
        "size:5b..1b",
        "size:0.5.3GB",
        "dm:2026-13-01",
        "dm:0d",
        "ext:",
        "ext:mp4,",
        "in:relative",
        "type:unknown",
        "size:>18446744073709551615B",
    ] {
        assert!(
            e.search(q, &Default::default())
                .err()
                .unwrap()
                .contains("예)"),
            "{q}"
        );
    }
    let mut s = SearchSession::default();
    for q in [
        "임시",
        "보고서 임시",
        "임시 보고서",
        "보고서 -임시",
        "보고서 -임시2",
        "ㅂ",
        "ㅂㄱ",
        "ㅂㄱㅅ",
        "ㅂㄱㅅ -임시",
        "\"ㅂㄱㅅ\"",
        "ext:p",
        "ext:pdf",
        "size:<1MB",
        "size:<10MB",
    ] {
        let opts = SearchOptions::default();
        assert_eq!(
            s.search(&e, q, &opts).unwrap().rows,
            e.search(q, &opts).unwrap().rows,
            "{q}"
        );
    }
}
#[test]
fn highlight_words_and_hangul_without_coloring_operators() {
    let h = Highlighter::new("ㅂㄱㅅ 2026 -임시 ext:pdf", SearchMode::Plain, false);
    assert_eq!(h.spans("😀보고서_2026 임시.pdf"), [2..5, 6..10]);
    let overlaps = Highlighter::new("보고 ㄱㅅ", SearchMode::Plain, false);
    assert_eq!(overlaps.spans("😀보고서.pdf"), vec![2..5]);
    let nested = Highlighter::new("report port repo", SearchMode::Plain, false);
    assert_eq!(nested.spans("report report"), vec![0..6, 7..13]);
}

#[test]
fn folders_unicode_and_mid_query_cache_edits_match_fresh_searches() {
    let names = [
        "Kelvin-long.ſvg",
        "Kelvin-long.svg",
        "other-long.svg",
        "Ⓐb.txt",
        "Ⓑ.svg",
        "보고서.k",
        "다른 문서",
        "보고서 2026.pdf",
        "a b.pdf",
        "abc.pdf",
    ];
    let e = Arc::new(SearchEngine::new(Arc::new(Index::from_parts(
        names
            .iter()
            .enumerate()
            .map(|(i, v)| Entry {
                name: v.to_string(),
                parent: (i % 2) as u32,
                size: Some(100),
                modified: None,
                created: None,
                is_dir: false,
            })
            .collect(),
        vec![r"C:\폴더\2026".into(), r"C:\폴더2\2025".into()],
    ))));
    let o = SearchOptions::default();
    assert_eq!(ids(&e, "kelvin-long.svg", &o), [0, 1]);
    assert_eq!(ids(&e, "ⓐb", &o), [3]);
    assert_eq!(ids(&e, r#"in:"C:\폴더""#, &o), [0, 2, 4, 6, 8]);
    assert_eq!(ids(&e, r#"in:"C:/" -in:"C:/폴더2/""#, &o), [0, 2, 4, 6, 8]);
    assert_eq!(
        ids(&e, r#"in:"c:/폴더" in:"C:\폴더2""#, &o),
        Vec::<u32>::new()
    );
    let wildcard = SearchOptions {
        mode: SearchMode::Wildcard,
        ..o.clone()
    };
    let mut cache = SearchSession::default();
    assert!(cache.search(&e, "long", &wildcard).unwrap().rows.is_empty());
    assert_eq!(
        cache.search(&e, "long *.svg", &wildcard).unwrap().rows,
        e.search("long *.svg", &wildcard).unwrap().rows
    );
    assert_eq!(
        ids(
            &e,
            r#"in:"C:\폴더" 2026"#,
            &SearchOptions {
                match_path: true,
                ..o.clone()
            }
        ),
        [0, 2, 4, 6, 8]
    );
    assert_eq!(
        ids(
            &e,
            "2026 폴더2 보고서",
            &SearchOptions {
                match_path: true,
                ..o.clone()
            }
        ),
        [7]
    );
    let mut session = SearchSession::default();
    for q in [
        "long",
        "-long",
        "-long -pdf",
        "-long -pdff",
        "b",
        "abc",
        "b abc",
        "abc b",
        "a b",
        r#""a b""#,
        "ㅂ",
        "ㅂㄱ",
        "ㄱ",
        "ㅂㄱㅅ",
        "ㅂㄱㅅ -임시",
        "보고서 2026",
        "2026 보고서",
        "2026 보고서 ext:pdf",
        "2026 ext:pdf",
        "ext:pdf",
    ] {
        let expected = e.search(q, &o).unwrap().rows;
        assert_eq!(session.search(&e, q, &o).unwrap().rows, expected, "{q}");
    }
}

#[test]
#[ignore = "checks a private copy without exposing its paths"]
fn fixed_snapshot_new_language_oracle() {
    let file = std::env::var_os("HYPERFINDER_PROFILE_CACHE").unwrap();
    let index = quickfind::cache::load(std::path::Path::new(&file), &[r"C:\".into()]).unwrap();
    let e = Arc::new(SearchEngine::new(Arc::new(index)));
    let mut want = vec![Vec::<u32>::new(); 17];
    let system: Vec<_> = e
        .index()
        .folders
        .iter()
        .map(|path| {
            let p = path.to_ascii_lowercase();
            p == r"c:\windows\system32" || p.starts_with(r"c:\windows\system32\")
        })
        .collect();
    let from = Local
        .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp();
    let until = Local
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp();
    let clock = std::time::Instant::now();
    for (id, item) in e.index().entries.iter().enumerate() {
        let name = item.name;
        let mut letters = String::new();
        if !name.is_ascii() {
            for c in name.chars() {
                match c {
                    '가'..='힣' => letters.push(
                        "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
                            .chars()
                            .nth((c as usize - 0xac00) / 588)
                            .unwrap(),
                    ),
                    '\u{1100}'..='\u{1112}' => letters.push(
                        "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
                            .chars()
                            .nth(c as usize - 0x1100)
                            .unwrap(),
                    ),
                    '\u{1161}'..='\u{1175}' | '\u{11a8}'..='\u{11c2}' => {}
                    _ => letters.push(c),
                }
            }
        }
        let ext = name.rsplit_once('.').map_or("", |p| p.1);
        let xls = !item.is_dir
            && ["xlsx", "xls", "csv"]
                .iter()
                .any(|s| ext.eq_ignore_ascii_case(s));
        let ext_lower = ext.to_ascii_lowercase();
        let doc = !item.is_dir
            && matches!(
                ext_lower.as_str(),
                "pdf"
                    | "hwp"
                    | "hwpx"
                    | "hwt"
                    | "doc"
                    | "docx"
                    | "docm"
                    | "xls"
                    | "xlsx"
                    | "xlsm"
                    | "ppt"
                    | "pptx"
                    | "pptm"
                    | "txt"
                    | "csv"
                    | "rtf"
                    | "odt"
                    | "ods"
                    | "odp"
                    | "md"
            );
        let photo = !item.is_dir
            && matches!(
                ext_lower.as_str(),
                "jpg"
                    | "jpeg"
                    | "png"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "tif"
                    | "tiff"
                    | "ico"
                    | "heic"
                    | "heif"
                    | "avif"
                    | "svg"
                    | "raw"
            );
        let movie = !item.is_dir
            && matches!(
                ext_lower.as_str(),
                "mp4"
                    | "mkv"
                    | "avi"
                    | "mov"
                    | "wmv"
                    | "webm"
                    | "mpeg"
                    | "mpg"
                    | "m4v"
                    | "flv"
                    | "ts"
            );
        let report = name.contains("보고서");
        let initial = letters.contains("ㅂㄱㅅ");
        for (col, hit) in [
            report && name.contains("2026"),
            initial,
            initial && name.contains("2026"),
            name.contains("월간 보고서"),
            !item.is_dir && report && ext.eq_ignore_ascii_case("pdf"),
            xls,
            !item.is_dir
                && item
                    .size
                    .is_some_and(|size| (1 << 20..=10 << 20).contains(&size)),
            report && !name.contains("임시"),
            letters.contains('ㅂ'),
            name.to_ascii_lowercase().contains("report")
                && name.to_ascii_lowercase().contains("test"),
            doc,
            photo,
            movie,
            !item.is_dir && item.size.is_some_and(|size| size > 100 << 20),
            item.modified
                .is_some_and(|time| (from..until).contains(&time)),
            system[item.parent as usize],
            !item.is_dir && ext_lower == "pdf",
        ]
        .into_iter()
        .enumerate()
        {
            if hit {
                want[col].push(id as u32);
            }
        }
    }
    println!("independent scan_ms={}", clock.elapsed().as_millis());
    let mut session = SearchSession::default();
    let opts = SearchOptions::default();
    for (q, i) in [
        ("ㅂ", 8),
        ("ㅂㄱㅅ", 1),
        ("ㅂㄱㅅ 2026", 2),
        ("보고서 2026", 0),
        ("2026 보고서", 0),
        (r#""월간 보고서""#, 3),
        ("보고서 ext:pdf", 4),
        ("ext:xlsx,xls,csv", 5),
        ("size:1MB..10MB", 6),
        ("보고서 -임시", 7),
        ("test report", 9),
        ("report test", 9),
        ("type:doc", 10),
        ("type:image", 11),
        ("type:video", 12),
        ("size:>100MB", 13),
        ("dm:2025-01-01..2025-12-31", 14),
        (r#"in:"C:\Windows\System32""#, 15),
        ("ext:pdf", 16),
    ] {
        let mut got = session.search(&e, q, &opts).unwrap();
        println!(
            "query {q:?} rows={} elapsed_ms={:.3}",
            got.rows.len(),
            got.elapsed_ms
        );
        got.rows.sort_unstable();
        assert!(
            got.rows == want[i],
            "independent oracle failed: {q} expected {}",
            want[i].len()
        );
        assert!(ids(&e, q, &opts) == want[i], "fresh search failed: {q}");
    }
}

#[test]
fn initials_quotes_and_negative_edits_have_the_same_order_with_and_without_history() {
    let names = [
        "까치.docx",
        "가치.docx",
        "까치.pdf",
        "ㄲㅊ.txt",
        "ㄱㅊ.txt",
        "가치 보고서.PDF",
        "보고서 가치.txt",
        "보고서 2026.pdf",
        "보고서  2026.pdf",
    ];
    let e = Arc::new(SearchEngine::new(Arc::new(Index::from_parts(
        names
            .into_iter()
            .enumerate()
            .map(|(id, name)| Entry {
                name: name.into(),
                parent: 0,
                size: Some(id as u64),
                modified: Some(30 - id as i64),
                is_dir: false,
                created: None,
            })
            .collect(),
        vec![r"C:\보고서 모음".into()],
    ))));
    let o = SearchOptions::default();
    assert_eq!(ids(&e, "ㄲㅊ", &o), [0, 2, 3]);
    assert_eq!(ids(&e, "ᄁᄎ", &o), [0, 2, 3]);
    assert_eq!(ids(&e, "ㄱㅊ", &o), [1, 4, 5, 6]);
    assert_eq!(ids(&e, r#""ㄲㅊ""#, &o), [3]);
    assert_eq!(ids(&e, r#""보고서 2026""#, &o), [7]);
    assert_eq!(ids(&e, "2026 보고서", &o), [7, 8]);
    let cases = [
        "ㄱ",
        "ㄱㅊ",
        "ㄲㅊ",
        "ㅂㄱㅅ",
        r#""ㄱㅊ""#,
        "가치",
        "가치 ㅂㄱㅅ",
        "ㅂㄱㅅ 가치",
        "-ㄱㅊ",
        "-ㄲㅊ",
        "-ㄱㅊ -ext:txt",
        "ext:txt",
        "ext:txt,pdf",
        "ㅂㄱㅅ ext:pdf",
        "보고서 -2026",
        "보고서 -202",
        "보고서 2026",
        r#""보고서 2026""#,
        "2026 보고서",
        "*.pdf",
        "*.pdf 가치",
        "*보* -ext:txt",
        "ㄱㅊ *.docx",
        "*치*",
        "*가치*",
        "??.txt",
        "",
    ];
    for paths in [false, true] {
        let mut session = SearchSession::default();
        let opts = |q: &str| SearchOptions {
            mode: if q.contains(['*', '?']) {
                SearchMode::Wildcard
            } else {
                SearchMode::Plain
            },
            match_path: paths,
            ..o.clone()
        };
        let expected = cases.map(|q| e.search(q, &opts(q)).unwrap().rows);
        for old in cases {
            for (i, q) in cases.iter().enumerate() {
                session.search(&e, old, &opts(old)).unwrap();
                let hit = session.search(&e, q, &opts(q)).unwrap();
                assert_eq!(hit.rows, expected[i], "{old:?} -> {q:?}, path={paths}");
            }
        }
    }
}
