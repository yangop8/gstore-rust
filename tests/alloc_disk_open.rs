//! Allocation guard for opening an on-disk database in Materialize mode, and a
//! RocksDB database: the dictionary read from it takes one heap block for each
//! term, the string the dictionary keeps, counted by the test binary's allocator
//! (`tests/common/alloc_counter.rs`). A second block for each — a copy on the
//! way from the file to the dictionary — was a good part of the time of such an
//! open, and what the opening thread frees between the blocks that stay is what
//! its allocator keeps from the system.

#[path = "common/alloc_counter.rs"]
mod alloc_counter;
mod common;

use std::fmt::Write as _;

use alloc_counter::blocks_during;
use common::tmp::TempDir;
use gstore::kvstore::DiskStore;

/// `n` triples of `2 * n + 1` terms.
fn triples(n: usize) -> String {
    let mut nt = String::new();
    for i in 0..n {
        writeln!(nt, "<http://ex/e{i}> <http://ex/p> \"text {i}\" .").unwrap();
    }
    nt
}

#[test]
fn a_dictionary_read_from_disk_takes_one_block_for_each_term() {
    const N: usize = 10_000;
    let mut nt = triples(N);
    // One literal kept outside its slot of the file's array, and one that is
    // not all ASCII.
    let long = "long ".repeat(400);
    writeln!(nt, "<http://ex/e0> <http://ex/p> \"{long}\" .").unwrap();
    writeln!(nt, "<http://ex/e1> <http://ex/p> \"caf\u{e9} \u{4e2d}\" .").unwrap();
    let dir = TempDir::new("alloc_open");
    let path = dir.path().join("kvstore.kv");
    drop(DiskStore::build_str(&path, 256, &nt).unwrap());

    let ds = DiskStore::open(&path, 256).unwrap();
    let (dict, blocks) = blocks_during(|| ds.dictionary().unwrap());
    let terms = dict.entity_num() + dict.literal_num() + dict.predicate_num();
    assert_eq!(terms, 2 * N + 3);
    assert!(dict.literal_id(&format!("\"{long}\"")).is_some());
    assert!(dict.literal_id("\"caf\u{e9} \u{4e2d}\"").is_some());
    // The strings (all but the long one are small blocks), and a few more.
    let small = blocks.small_allocs as usize;
    assert!(
        (terms - 1..terms + 100).contains(&small),
        "{blocks:?}, {terms} terms"
    );
    assert!(blocks.small_left as usize >= terms - 1, "{blocks:?}");
}

#[cfg(feature = "rocksdb")]
#[test]
fn a_dictionary_read_from_rocksdb_takes_one_block_for_each_term() {
    use gstore::db::OpenOptions;
    use gstore::Database;

    const N: usize = 2000;
    let dir = TempDir::reserve("alloc_open_rocks");
    drop(Database::build_rocksdb_from_str("alloc", dir.path(), &triples(N)).unwrap());
    let options = OpenOptions::new();
    let (db, blocks) = blocks_during(|| Database::open_rocksdb_with(dir.path(), &options).unwrap());
    let terms = db.dict().entity_num() + db.dict().literal_num() + db.dict().predicate_num();
    assert_eq!(terms, 2 * N + 1);
    // RocksDB's own blocks are not counted: it is not written in Rust.
    let small = blocks.small_allocs as usize;
    assert!(
        (terms..terms + 500).contains(&small),
        "{blocks:?}, {terms} terms"
    );
}
