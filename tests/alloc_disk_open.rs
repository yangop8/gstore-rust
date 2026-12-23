//! Allocation guard for opening an on-disk database in Materialize mode: the
//! dictionary read from it takes one heap block for each term, the string the
//! dictionary keeps, counted by the test binary's allocator
//! (`tests/common/alloc_counter.rs`). A second block for each — a copy on the
//! way from the page to the dictionary — was a good part of the time of such an
//! open, and what the opening thread frees between the blocks that stay is what
//! its allocator keeps from the system.

#[path = "common/alloc_counter.rs"]
mod alloc_counter;
mod common;

use std::fmt::Write as _;

use alloc_counter::blocks_during;
use common::tmp::TempDir;
use gstore::kvstore::DiskStore;

#[test]
fn a_dictionary_read_from_disk_takes_one_block_for_each_term() {
    const N: usize = 10_000;
    let mut nt = String::new();
    for i in 0..N {
        writeln!(nt, "<http://ex/e{i}> <http://ex/p> \"text {i}\" .").unwrap();
    }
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
