//! An on-disk database whose parts are read side by side in Materialize mode
//! opens as one whose parts are read one after the other: the same database,
//! and of several damaged parts the same error, however many threads the
//! process has left.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use super::load_threads::LoadThreads;
use super::persist::MATERIALIZE_SIDE_BY_SIDE_FROM;
use super::*;
use crate::kvstore::format::{
    ENTITY2ID, GSPO, ID2ENTITY, ID2LITERAL, NROOTS_V1, ROOT_ENTITY_COUNT, ROOT_LITERAL_COUNT,
    ROOT_PRED_COUNT, ROOT_QUAD_COUNT, ROOT_TRIPLE_COUNT, SPO,
};
#[cfg(unix)]
use crate::kvstore::pager::lock_shares;
use crate::kvstore::{DiskStore, Pager, PAGE_SIZE};
use crate::store::TripleStore;

/// A temporary directory, removed on drop (also when an assertion fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gstore_disk_{tag}_{}", std::process::id()));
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

/// xorshift: the same numbers in every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// An on-disk database `<base>/whole.db` with `default` triples in the default
/// graph and `named` in three named graphs (some deleted again, which freed
/// ids in between), some of whose strings are too long for a slot of the
/// dictionary's arrays, and with a VS-tree that is up to date.
fn build(base: &Path, default: usize, named: usize) -> PathBuf {
    let mut rng = Rng(0x9E37_79B9);
    let mut quads = String::new();
    for i in 0..default + named {
        let (s, p) = (rng.below(default + named), rng.below(9));
        let object = match rng.below(4) {
            0 => format!("<http://ex/n{}>", rng.below(default + named)),
            1 if i % 40 == 0 => format!("\"{}\"", "pages ".repeat(300 + i % 38)),
            _ => format!("\"text {}\"", rng.below(default + named)),
        };
        let graph = match i.checked_sub(default) {
            None => String::new(),
            Some(i) => format!("<http://ex/g{}>", i % 3),
        };
        quads.push_str(&format!(
            "<http://ex/n{s}> <http://ex/p{p}> {object} {graph} .\n"
        ));
    }
    let nq = base.join("data.nq");
    fs::write(&nq, quads).unwrap();
    let dir = base.join("whole.db");
    Database::build_disk(&dir, &[&nq]).unwrap();
    let options = OpenOptions::new().with_disk_query_mode(DiskQueryMode::Materialize);
    let mut db = Database::open_with(&dir, &options).unwrap();
    for gone in ["?s <http://ex/p0> ?o", "GRAPH ?g { ?s <http://ex/p0> ?o }"] {
        db.query(&format!("DELETE WHERE {{ {gone} }}")).unwrap();
    }
    db.reclaim_unused().unwrap();
    db.rebuild_index();
    drop(db);
    // An open builds the VS-tree file the deletes made stale.
    drop(Database::open_with(&dir, &options).unwrap());
    dir
}

/// Everything an open reads: the dictionary (ids, free ids) and the stores.
type State = (Vec<u8>, Vec<u8>, BTreeMap<u32, Vec<u8>>);

fn state<'a>(
    dict: &Dictionary,
    store: &TripleStore,
    named: impl IntoIterator<Item = (&'a u32, &'a TripleStore)>,
) -> State {
    let bytes = |store: &TripleStore| bincode::serialize(store).unwrap();
    (
        bincode::serialize(dict).unwrap(),
        bytes(store),
        named.into_iter().map(|(&g, st)| (g, bytes(st))).collect(),
    )
}

/// The store of the database in `dir`, unless opening the file fails already.
fn store_of(dir: &Path) -> Result<DiskStore> {
    DiskStore::open_with(dir.join(KV_FILE), 64, true)
}

/// What an open must find, or the text of its error: the parts read one after
/// the other, up to the first that cannot be read.
fn one_after_the_other(dir: &Path) -> std::result::Result<State, String> {
    let read = || -> Result<State> {
        let ds = store_of(dir)?;
        let (dict, store) = ds.to_memory()?;
        Ok(state(&dict, &store, &ds.named_to_memory()?))
    };
    read().map_err(|e| e.to_string())
}

/// Open `dir` with at most `limit` loading threads, or for 0 as a small
/// database, without sharing its parts out; returns the threads started as well.
fn open(dir: &Path, limit: usize) -> (std::result::Result<State, String>, usize) {
    let threads = LoadThreads::new(limit);
    let from = if limit == 0 { u64::MAX } else { 0 };
    let read = || -> Result<State> {
        let db = Database::load_disk_materialize(dir, store_of(dir)?, &threads, from)?;
        assert!(db.stats().index_valid);
        // What the threads read the file through is closed.
        #[cfg(unix)]
        assert_eq!(lock_shares(&dir.join(KV_FILE)), 1);
        let Backend::Memory(store) = &db.store else {
            panic!("a working set in memory");
        };
        Ok(state(&db.dict, store, db.named.iter()))
    };
    let opened = read().map_err(|e| e.to_string());
    (opened, threads.started.load(Ordering::Relaxed))
}

#[test]
fn parts_read_side_by_side_are_the_database_stored() {
    let tmp = TempDir::new("equal");
    for (default, named) in [(1200, 0), (0, 1200), (700, 700), (1, 0), (0, 0)] {
        let dir = build(&tmp.0, default, named);
        let kv = fs::read(dir.join(KV_FILE)).unwrap();
        let want = one_after_the_other(&dir).unwrap();
        if default + named > 1 {
            let ds = store_of(&dir).unwrap();
            assert!(ds.free_counts()[0] > 0 && ds.free_counts()[1] > 0);
            assert_eq!(want.2.len(), if named > 0 { 3 } else { 0 });
        }
        for limit in [0, 1, 2, 3, 4, 9] {
            let (got, started) = open(&dir, limit);
            assert!(got.unwrap() == want, "{default} {named}, {limit} threads");
            // The dictionary is the longest part, and one thread enough for
            // the other two.
            let shared_out = limit >= 2 && default + named > 1;
            assert!(
                started <= 1 && (started == 1 || !shared_out),
                "{limit}: {started}"
            );
        }
        // Reading them wrote nothing.
        assert!(fs::read(dir.join(KV_FILE)).unwrap() == kv);
        // They are short: an open of this database starts no thread.
        let threads = LoadThreads::new(4);
        let ds = store_of(&dir).unwrap();
        Database::load_disk_materialize(&dir, ds, &threads, MATERIALIZE_SIDE_BY_SIDE_FROM).unwrap();
        assert_eq!(threads.started.load(Ordering::Relaxed), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Threads that read one page cache would wait for each other: a store that no
/// second reader finds in its file is read by the opening thread alone.
#[test]
fn a_store_with_uncommitted_pages_is_read_by_one_thread() {
    let tmp = TempDir::new("uncommitted");
    let dir = build(&tmp.0, 300, 300);
    let threads = LoadThreads::new(4);
    let mut ds = store_of(&dir).unwrap();
    let new = ("<http://ex/new>", "<http://ex/p1>", "\"new\"");
    assert!(ds.insert_keys(new.0, new.1, new.2, true).unwrap());
    let counts = (ds.triple_count(), ds.quad_count());
    let db = Database::load_disk_materialize(&dir, ds, &threads, 0).unwrap();
    assert_eq!(threads.started.load(Ordering::Relaxed), 0);
    let quads: u64 = db.named.values().map(|st| st.triple_count()).sum();
    assert_eq!((db.stats().triple_num, quads), counts);
    assert!(db.dict.literal_id(new.2).is_some());
}

/// Copies of one database that a test damages.
struct Damaged {
    whole: PathBuf,
    kv: Vec<u8>,
    dir: PathBuf,
}

impl Damaged {
    fn new(tmp: &TempDir) -> Damaged {
        let whole = build(&tmp.0, 500, 400);
        let kv = fs::read(whole.join(KV_FILE)).unwrap();
        let dir = tmp.0.join("damaged.db");
        Damaged { whole, kv, dir }
    }

    /// A copy of the database whose store file is `kv`.
    fn copy(&self, kv: &[u8]) -> &Path {
        let _ = fs::remove_dir_all(&self.dir);
        fs::create_dir_all(&self.dir).unwrap();
        fs::write(self.dir.join(KV_FILE), kv).unwrap();
        fs::copy(
            self.whole.join(VSTREE_KV_FILE),
            self.dir.join(VSTREE_KV_FILE),
        )
        .unwrap();
        &self.dir
    }

    /// Every way to open a copy whose store file is `kv` gives what reading the
    /// parts in order gives. Returns the error, if it is one.
    fn check(&self, kv: &[u8], what: &str) -> Option<String> {
        let want = one_after_the_other(self.copy(kv));
        for limit in 0..=4 {
            // Opened again from the damaged file: a mismatch of the counts in
            // it has the VS-tree rebuilt, which writes.
            let (got, _) = open(self.copy(kv), limit);
            match (&got, &want) {
                (Err(got), Err(want)) => assert_eq!(got, want, "{what}, {limit} threads"),
                _ => assert!(got == want, "{what}, {limit} threads"),
            }
        }
        want.err()
    }
}

#[test]
fn of_several_damaged_parts_the_first_is_reported() {
    let tmp = TempDir::new("damaged");
    let damaged = Damaged::new(&tmp);
    let kv = damaged.whole.join(KV_FILE);
    // The first page of each part, damaged so that each gives another error.
    let page = |slot: usize| Pager::open(&kv, 8).unwrap().root(slot) as usize;
    let marks: [(usize, u8); 4] = [
        (page(ID2ENTITY), 0xff),
        (page(ID2LITERAL), 0xfe),
        (page(SPO), 0xff),
        (page(GSPO), 0xff),
    ];
    let smashed = |mask: u32| {
        let mut bytes = damaged.kv.clone();
        for (i, &(page, byte)) in marks.iter().enumerate() {
            if mask & (1 << i) != 0 {
                bytes[page * PAGE_SIZE..][..PAGE_SIZE].fill(byte);
            }
        }
        bytes
    };
    let alone: Vec<String> = (0..marks.len())
        .map(|i| damaged.check(&smashed(1 << i), "one part").unwrap())
        .collect();
    let distinct: HashSet<&String> = alone.iter().collect();
    // The literals and the entities may fail alike: they are one part.
    assert!(distinct.len() >= 3, "{alone:?}");
    assert_ne!(alone[2], alone[3]);
    for mask in 1..16u32 {
        let first = mask.trailing_zeros() as usize;
        let error = damaged.check(&smashed(mask), &format!("{mask:04b}"));
        assert_eq!(error.as_ref(), Some(&alone[first]), "{mask:04b}");
    }
    // What the open does not read does not matter.
    let mut bytes = damaged.kv.clone();
    bytes[page(ENTITY2ID) * PAGE_SIZE..][..PAGE_SIZE].fill(0xff);
    assert_eq!(damaged.check(&bytes, "key tree"), None);
}

#[test]
fn a_damaged_file_opens_as_before_or_fails_with_the_same_error() {
    let tmp = TempDir::new("random");
    let damaged = Damaged::new(&tmp);
    let pages = damaged.kv.len() / PAGE_SIZE;
    let mut rng = Rng(77);
    let (mut opened, mut failed) = (0, HashSet::new());
    for round in 0..120 {
        let mut bytes = damaged.kv.clone();
        for _ in 0..1 + rng.below(3) {
            // Any page but the header.
            let at = PAGE_SIZE * (1 + rng.below(pages - 1));
            match rng.below(4) {
                0 => bytes[at..at + PAGE_SIZE].fill(0xff),
                1 => bytes[at..at + PAGE_SIZE].fill(0),
                2 => {
                    let other = PAGE_SIZE * (1 + rng.below(pages - 1));
                    bytes.copy_within(other..other + PAGE_SIZE, at);
                }
                _ => bytes[at + rng.below(PAGE_SIZE)] ^= 1 << rng.below(8),
            }
        }
        match damaged.check(&bytes, &format!("round {round}")) {
            None => opened += 1,
            Some(error) => {
                failed.insert(error);
            }
        }
    }
    assert!(
        opened >= 5 && failed.len() >= 5,
        "{opened} opened, {failed:?}"
    );
}

#[test]
fn wrong_counts_in_the_header_change_nothing_but_who_reads_what() {
    let tmp = TempDir::new("counts");
    let damaged = Damaged::new(&tmp);
    let root = |slot: usize| 16 + 8 * slot;
    const { assert!(ROOT_QUAD_COUNT < NROOTS_V1) };
    for slot in [
        ROOT_TRIPLE_COUNT,
        ROOT_QUAD_COUNT,
        ROOT_ENTITY_COUNT,
        ROOT_LITERAL_COUNT,
        ROOT_PRED_COUNT,
    ] {
        for count in [0, 3, 1 << 33, u64::MAX] {
            let mut bytes = damaged.kv.clone();
            bytes[root(slot)..][..8].copy_from_slice(&u64::to_le_bytes(count));
            damaged.check(&bytes, &format!("count {slot}: {count}"));
        }
    }
}
