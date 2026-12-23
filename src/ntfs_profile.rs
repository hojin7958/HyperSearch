// Compare the same checkpoint workload in an isolated process for each build.
// No journal access, live config or watcher. Only aggregate counts leave the fixture.
use super::*;
fn private_mib() -> f64 {
    use windows_sys::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
    unsafe {
        let mut pm: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let size = std::mem::size_of_val(&pm) as u32;
        assert_ne!(
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut pm as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                size
            ),
            0
        );
        pm.PrivateUsage as f64 / 1048576.
    }
}
#[test]
#[ignore = "isolated comparison requires a private copy of a C: NTFS sidecar"]
fn fixed_resident_checkpoints() {
    let input =
        PathBuf::from(std::env::var_os("HYPERFINDER_NTFS_SNAPSHOT").expect("private C: sidecar"));
    let dir = std::env::temp_dir().join(format!(
        "hyperfinder-replay-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let clock = Instant::now();
    let mut index = ResidentIndex::new(vec![r"C:\".into()], vec![], Some(&input));
    let startup = clock.elapsed().as_secs_f64() * 1000.;
    let initial = private_mib();
    let initial_len = index.volumes[&b'C'].snapshot.nodes.len();
    assert!(initial_len > 10000);
    let mut timings = Vec::new();
    for round in 0..6u64 {
        let state = index.volumes.get_mut(&b'C').unwrap();
        let root = live_record(state, 5).unwrap().frn;
        // Use otherwise vacant file numbers. First round grows both vectors,
        // then a stable population alternates metadata, name and deletion edits.
        let first = FRN_MASK - 10000;
        if round == 0 {
            assert!(
                state
                    .snapshot
                    .nodes
                    .iter()
                    .all(|n| n.frn & FRN_MASK < first)
            );
        }
        for i in 0..2048u64 {
            let frn = first + i;
            let entry = (round % 2 == 0 || i % 4 != 0).then(|| Parsed {
                frn: frn | (1 << 48),
                size: Some(1000 + i),
                modified: Some(1700000000 + round as i64),
                names: vec![FileName {
                    parent: root,
                    namespace: 1,
                    name: format!("hyperfinder-qa-{round}-{i}.txt"),
                }],
                ..Parsed::default()
            });
            state.pending.insert(frn, entry);
        }
        index.dirty = true;
        let path = dir.join("output.bin");
        let start = Instant::now();
        let count = index.checkpoint(&path).unwrap();
        let time = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(
            index.volumes[&b'C'].snapshot.nodes.len(),
            initial_len + if round % 2 == 0 { 2048 } else { 1536 }
        );
        timings.push(serde_json::json!({"round":round,"checkpoint_ms":time,"private_mib":private_mib(),"count":count}));
        if round == 5 {
            let loaded = crate::cache::load(&path, &[r"C:\".into()]).unwrap();
            assert_eq!(loaded.len(), count);
            assert_eq!(
                loaded
                    .entries
                    .iter()
                    .filter(|v| v.name.starts_with("hyperfinder-qa-5-"))
                    .count(),
                1536
            );
            drop(loaded);
            let loaded = load_snapshots(&path.with_extension("ntfs.bin")).unwrap();
            assert_eq!(loaded[0].nodes.len(), initial_len + 1536);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(path.with_extension("ntfs.bin")).unwrap();
    }
    std::fs::remove_dir(dir).unwrap();
    println!(
        "CHECKPOINT {}",
        serde_json::json!({"startup_ms":startup,"initial_mib":initial,"entries":initial_len,"samples":timings})
    );
}

#[test]
#[ignore = "full equivalence audit requires a private copy of a C: NTFS sidecar"]
fn fixed_volume_projection_equivalence() {
    let input =
        PathBuf::from(std::env::var_os("HYPERFINDER_NTFS_SNAPSHOT").expect("private C: sidecar"));
    let snapshots = load_snapshots(&input).unwrap();
    let source = snapshots.iter().find(|s| s.drive == b'C').unwrap();
    let mut fast = Index::default();
    let mut generic = Index::default();
    let root = r"C:\";
    assert!(append_volume(&mut fast, source, root).unwrap());
    append_index_reference(
        &mut generic,
        source,
        &["c:".to_string()],
        root.to_string(),
        true,
    )
    .unwrap();
    assert_eq!(fast.len(), generic.len());
    assert_eq!(fast.skipped, generic.skipped);
    assert_eq!(fast.folders.len(), generic.folders.len());
    for (row, (a, b)) in fast.entries.iter().zip(generic.entries.iter()).enumerate() {
        assert!(
            a.name == b.name
                && a.parent == b.parent
                && a.is_dir == b.is_dir
                && a.size == b.size
                && a.modified == b.modified
                && a.created == b.created,
            "different row {row}"
        );
    }
    for (id, (a, b)) in fast.folders.iter().zip(generic.folders.iter()).enumerate() {
        assert!(a == b, "different folder {id}");
    }
    println!(
        "equivalent entries={} folders={} skipped={}",
        fast.len(),
        fast.folders.len(),
        fast.skipped
    );
}

fn entry(id: u64, parent: u64, name: &str) -> Parsed {
    Parsed {
        frn: id | (2 << 48),
        is_dir: id == 5,
        size: Some(35),
        created: Some(-123),
        modified: Some(i64::MAX),
        names: vec![FileName {
            parent: parent | (2 << 48),
            namespace: 1,
            name: name.into(),
        }],
        ..Parsed::default()
    }
}
#[test]
fn sorted_delta_preserves_links_dates_and_recovers_failed_save() {
    let dir = std::env::temp_dir().join(format!(
        "hyperfinder-delta-retry-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut snapshot = Snapshot {
        drive: b'C',
        next_usn: 112,
        journal_id: 19,
        ..Default::default()
    };
    for (id, name) in [
        (5, "."),
        (25, "기존.txt"),
        (30, "유지.md"),
        (40, "삭제.txt"),
        (60, "마지막.log"),
    ] {
        snapshot.add(&entry(id, 5, name)).unwrap();
    }
    let mut renamed = entry(25, 5, "새이름.txt");
    renamed.names.extend(entry(25, 5, "다른 링크.txt").names);
    renamed.frn = 25 | (4 << 48);
    renamed.created = Some(0);
    renamed.modified = Some(3_200_000_000);
    let wrong = HashMap::from([(25, Some(entry(26, 5, "broken")))]);
    assert!(merge_records(&mut snapshot, &wrong).is_err());
    assert_eq!(snapshot.name(&snapshot.nodes[1]), "기존.txt");
    let mut index = ResidentIndex::new(vec![r"C:\".into()], vec![], None);
    let pending = HashMap::from([
        (20, Some(entry(20, 5, "추가.pdf"))),
        (25, Some(renamed)),
        (40, None),
        (65, Some(entry(65, 5, "끝.pdf"))),
    ]);
    index.volumes.insert(
        b'C',
        LiveVolume {
            snapshot,
            pending,
            retry_at: Instant::now(),
        },
    );
    index.dirty = true;
    index.structural = true;
    // Fail after merging, before the public checkpoint. The old pointer is
    // untouched, and the same in-memory data must be sufficient for retry.
    let blocked = dir.join("not-a-folder");
    std::fs::write(&blocked, b"unchanged").unwrap();
    assert!(index.checkpoint(&blocked.join("next.bin")).is_err());
    assert!(index.dirty() && index.needs_checkpoint());
    assert_eq!(std::fs::read(&blocked).unwrap(), b"unchanged");
    let file = dir.join("snapshot-2.bin");
    assert_eq!(index.checkpoint(&file).unwrap(), 6);
    let reloaded = ResidentIndex::new(
        vec![r"C:\".into()],
        vec![],
        Some(&file.with_extension("ntfs.bin")),
    );
    let state = &reloaded.volumes[&b'C'];
    assert_eq!(state.snapshot.next_usn, 112);
    assert_eq!(state.snapshot.journal_id, 19);
    assert!(live_record(state, 40).is_none());
    assert_eq!(live_record(state, 25).unwrap().frn, 25 | (4 << 48));
    assert_eq!(live_record(state, 25).unwrap().names.len(), 2);
    let rows = crate::cache::load(&file, &[r"C:\".into()]).unwrap();
    assert_eq!(
        rows.entries.iter().map(|e| e.name).collect::<Vec<_>>(),
        [
            "추가.pdf",
            "새이름.txt",
            "다른 링크.txt",
            "유지.md",
            "마지막.log",
            "끝.pdf"
        ]
    );
    assert_eq!(rows.entry(1).created, Some(0));
    assert_eq!(rows.entry(1).modified, Some(3_200_000_000));
    assert_eq!(rows.entry(3).created, Some(-123));
    assert_eq!(rows.entry(3).modified, Some(i64::MAX));
    for path in [blocked, file.with_extension("ntfs.bin"), file] {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn bulk_delta_matches_stable_reference_across_reused_slots() {
    let mut snapshot = Snapshot::default();
    for i in 0..70_000u64 {
        snapshot.add(&entry(i * 2, 5, &format!("old-{i}"))).unwrap();
    }
    let mut pending = HashMap::new();
    for i in 0..35_000u64 {
        pending.insert(
            i * 3,
            (i % 4 != 1).then(|| entry(i * 3, 5, &format!("new-{i}"))),
        );
    }
    let mut expected = Vec::new();
    for i in 0..140_000u64 {
        match pending.get(&i) {
            Some(Some(e)) => expected.push((i, e.names[0].name.clone())),
            Some(None) => {}
            None if i % 2 == 0 => expected.push((i, format!("old-{}", i / 2))),
            None => {}
        }
    }
    merge_records(&mut snapshot, &pending).unwrap();
    assert_eq!(snapshot.nodes.len(), expected.len());
    for (n, (id, name)) in snapshot.nodes.iter().zip(expected) {
        assert_eq!(n.frn & FRN_MASK, id);
        assert_eq!(snapshot.name(n), name);
        assert_eq!(snapshot.times.optional(n.modified), Some(i64::MAX));
    }
    assert_eq!(snapshot.times.0.len(), snapshot.nodes.len() * 2);
}

#[test]
fn block_reader_checks_order_truncation_and_wide_times_across_blocks() {
    let block = 16_384;
    let count = 4 * block + 3;
    let mut data = vec![0u8; count * 48];
    for (i, record) in data.as_chunks_mut::<48>().0.iter_mut().enumerate() {
        record[..8].copy_from_slice(&(i as u64).to_le_bytes());
        record[32..40].copy_from_slice(&i64::MAX.to_le_bytes());
        record[40..48].copy_from_slice(&MISSING_TIME.to_le_bytes());
    }
    for len in [0, 3, block, block + 1, block * 2, block * 2 + 1, count] {
        let mut input = data.as_slice();
        let (nodes, times) = read_nodes(&mut input, len).unwrap();
        assert_eq!(input.len(), (count - len) * 48);
        assert_eq!(nodes.len(), len);
        assert_eq!(times.0.len(), len);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(node.frn, i as u64);
            assert_eq!(times.optional(node.created), Some(i64::MAX));
            assert_eq!(times.optional(node.modified), None);
        }
    }
    assert!(read_nodes(&mut &data[..data.len() - 1], count).is_err());
    // Reject early without leaving the producer waiting for a free block.
    data[block * 48..block * 48 + 8].fill(0);
    assert!(read_nodes(&mut data.as_slice(), count).is_err());
}
