//! A snapshot whose files are decoded side by side opens as one whose files
//! are decoded one after the other: the same database, and of several damaged
//! files the same error, however many threads the process has left.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use super::load_threads::LoadThreads;
use super::*;

const MEMBERS: [&str; 4] = ["dict.bin", "store.bin", "named.bin", "vstree.bin"];

/// A temporary directory, removed on drop (also when an assertion fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gstore_snap_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A database with two named graphs and freed ids, saved in `dir`. Its members
/// are about equally large, so two threads beside the opening one pay.
fn saved(dir: &Path) {
    let mut db = Database::new("side");
    let mut n = 7u32;
    let mut next = |below: u32| {
        n = n.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (n >> 16) % below
    };
    for (graph, triples) in [
        ("", 400),
        ("GRAPH <http://ex/g1>", 200),
        ("GRAPH <http://ex/g2>", 200),
    ] {
        let mut data = String::new();
        for _ in 0..triples {
            let (s, p, o) = (next(90), next(6), next(60));
            let object = match next(2) {
                0 => format!("<http://ex/n{o}>"),
                _ => format!("\"text {o}\""),
            };
            data.push_str(&format!("<http://ex/n{s}> <http://ex/p{p}> {object} .\n"));
        }
        let update = match graph {
            "" => format!("INSERT DATA {{ {data} }}"),
            _ => format!("INSERT DATA {{ {graph} {{ {data} }} }}"),
        };
        db.query(&update).unwrap();
    }
    db.query("DELETE WHERE { <http://ex/n5> ?p ?o }").unwrap();
    db.reclaim_unused().unwrap();
    db.rebuild_index();
    db.save(dir).unwrap();
}

/// Open `dir` with at most `limit` loading threads, or for 0 as a small
/// snapshot, without a queue; returns the threads started as well.
fn open(dir: &Path, limit: usize) -> (Result<Database>, usize) {
    let threads = LoadThreads::new(limit);
    let from = if limit == 0 { u64::MAX } else { 0 };
    let db = Database::read_snapshot_with(dir, &threads, from);
    (db, threads.started.load(Ordering::Relaxed))
}

#[test]
fn members_decoded_side_by_side_are_the_database_saved() {
    let tmp = TempDir::new("equal");
    let dir = tmp.0.join("side.db");
    saved(&dir);
    for (limit, threads) in [(0, 0), (1, 0), (2, 1), (3, 2), (4, 2), (9, 2)] {
        let (db, started) = open(&dir, limit);
        let db = db.unwrap();
        // One thread for each place left, up to the two the sizes of the
        // members call for; the second only if the first has ended when there
        // is one place.
        assert!(started >= threads && started <= 2, "{limit}: {started}");
        assert!(limit > 1 || started == 0, "{limit}: {started}");
        let copy = tmp.0.join(format!("copy{limit}.db"));
        db.save(&copy).unwrap();
        for file in MEMBERS {
            let (a, b) = (fs::read(dir.join(file)), fs::read(copy.join(file)));
            assert!(a.unwrap() == b.unwrap(), "{file}, {limit} threads");
        }
        assert_eq!(db.named_graphs().len(), 2);
        assert!(db.stats().index_valid);
    }
    // The members are small: an open of this database starts no thread.
    let threads = LoadThreads::new(4);
    Database::read_snapshot_with(&dir, &threads, super::persist::SIDE_BY_SIDE_FROM).unwrap();
    assert_eq!(threads.started.load(Ordering::Relaxed), 0);
}

#[test]
fn of_several_damaged_members_the_first_is_reported() {
    let tmp = TempDir::new("damaged");
    let whole = tmp.0.join("whole.db");
    saved(&whole);
    let error = |dir: &Path, limit| match open(dir, limit).0 {
        Ok(_) => String::new(),
        Err(e) => e.to_string().replace(&*dir.to_string_lossy(), "DIR"),
    };
    // Three kinds of damage: cut short, a wrong length at the start, gone.
    // (A cut only in the last bytes is found after everything else was read,
    // so the thread that decodes that member fails last.)
    let damage = |file: &Path, kind: u32| {
        let mut bytes = fs::read(file).unwrap();
        match kind {
            0 => bytes.truncate(bytes.len() - 1),
            1 => bytes.iter_mut().take(8).for_each(|b| *b = 0xff),
            _ => return fs::remove_file(file).unwrap(),
        }
        fs::write(file, bytes).unwrap();
    };
    // Damage in the members of `mask`, member `i` of them of kind `kind + i`.
    let damaged = |mask: u32, kind: u32, wrong_counts: bool| {
        let dir = tmp.0.join("damaged.db");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for file in MEMBERS.iter().chain(&["meta.bin"]) {
            fs::copy(whole.join(file), dir.join(file)).unwrap();
        }
        for (i, file) in (0..).zip(MEMBERS) {
            if mask & (1 << i) != 0 {
                damage(&dir.join(file), (kind + i) % 3);
            }
        }
        if wrong_counts {
            // The triple count is the meta file's first number.
            let mut meta = fs::read(dir.join("meta.bin")).unwrap();
            let at = meta.len() - 32;
            meta[at] ^= 1;
            fs::write(dir.join("meta.bin"), meta).unwrap();
        }
        dir
    };
    let counts = error(&damaged(0, 0, true), 0);
    assert!(counts.contains("corrupt database: meta says"), "{counts}");
    for kind in 0..3 {
        // The error of each member alone; none for the VS-tree, which is
        // rebuilt, nor for a missing named.bin.
        let alone: Vec<String> = (0..4)
            .map(|i| error(&damaged(1 << i, kind, false), 0))
            .collect();
        assert!(!alone[0].is_empty() && !alone[1].is_empty(), "{alone:?}");
        assert_eq!(alone[2].is_empty(), (kind + 2) % 3 == 2, "{alone:?}");
        assert!(alone[3].is_empty(), "{alone:?}");
        for mask in 0..16u32 {
            for wrong_counts in [false, true] {
                let dir = damaged(mask, kind, wrong_counts);
                let first = (0..4)
                    .filter(|i| mask & (1 << i) != 0)
                    .map(|i| &alone[i])
                    .find(|e| !e.is_empty());
                let want = match first {
                    Some(error) => error.clone(),
                    None if wrong_counts => counts.clone(),
                    None => String::new(),
                };
                for limit in 0..=4 {
                    assert_eq!(error(&dir, limit), want, "{mask:04b}, {limit} threads");
                }
            }
        }
    }
}
