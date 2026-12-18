//! RocksDB scans through pooled iterators answer like the in-memory store
//! through every kind of write (feature `rocksdb` only).
//!
//! A RocksDB store leases the iterators of its triple scans from a pool and
//! gives them back; every write empties the pool (see
//! `gstore::backend::rocks`). Here a seeded random run of `INSERT DATA`,
//! `DELETE DATA`, whole-subject `DELETE WHERE` churn, committed and
//! rolled-back transactions and memtable flushes goes to a RocksDB database
//! and an in-memory one, and after every step each query answers the same on
//! both — as a multiset, in order where the query orders — and the same, in
//! the same order, with the top-k optimizations on and off.

#![cfg(feature = "rocksdb")]

mod common;

use common::tmp::TempDir;
use gstore::query::{QueryResult, TopKOptions};
use gstore::Database;

const QUERIES: &[(&str, bool)] = &[
    // (query, ordered)
    ("SELECT ?s ?o WHERE { ?s <http://ex/p0> ?o }", false),
    ("SELECT ?p ?o WHERE { <http://ex/s3> ?p ?o }", false),
    ("SELECT ?s ?p WHERE { ?s ?p <http://ex/s5> }", false),
    (
        "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?x . ?x <http://ex/p0> ?o }",
        false,
    ),
    ("SELECT DISTINCT ?p WHERE { ?s ?p ?o }", false),
    ("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }", true),
    (
        "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?s",
        true,
    ),
    (
        "SELECT ?s ?o WHERE { ?s <http://ex/p2> ?o } ORDER BY DESC(?o) ?s LIMIT 5",
        true,
    ),
    (
        "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o } ORDER BY ?s ?o LIMIT 7 OFFSET 2",
        true,
    ),
    (
        "SELECT ?o WHERE { <http://ex/s7> <http://ex/p2> ?o } ORDER BY ?o",
        true,
    ),
];

/// A small deterministic generator (no dependency, the same run every time).
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// One triple of the universe: 30 subjects, four predicates; `p1` links
/// subjects, `p2` has integer objects.
fn triple(r: &mut Lcg) -> String {
    let s = r.below(30);
    match r.below(4) {
        1 => format!(
            "<http://ex/s{s}> <http://ex/p1> <http://ex/s{}> .",
            r.below(30)
        ),
        2 => format!(
            "<http://ex/s{s}> <http://ex/p2> \"{}\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
            r.below(60)
        ),
        p => format!(
            "<http://ex/s{s}> <http://ex/p{p}> <http://ex/s{}> .",
            r.below(30)
        ),
    }
}

fn data(r: &mut Lcg, n: usize) -> String {
    (0..n).map(|_| triple(r)).collect::<Vec<_>>().join("\n")
}

fn rows(db: &mut Database, q: &str) -> Vec<Vec<Option<String>>> {
    match db.query(q).unwrap_or_else(|e| panic!("{q}: {e}")) {
        QueryResult::Select(rs) => rs.rows,
        other => panic!("{q}: {other:?}"),
    }
}

fn check(rocks: &mut Database, mem: &mut Database, step: &str) {
    for &(q, ordered) in QUERIES {
        rocks.set_topk_options(TopKOptions::ALL);
        let on = rows(rocks, q);
        rocks.set_topk_options(TopKOptions::NONE);
        let off = rows(rocks, q);
        assert_eq!(on, off, "{step}: top-k on/off differ: {q}");
        let mut got = on;
        let mut want = rows(mem, q);
        if !ordered {
            got.sort();
            want.sort();
        }
        assert_eq!(got, want, "{step}: {q}");
    }
    rocks.set_topk_options(TopKOptions::ALL);
}

fn update(rocks: &mut Database, mem: &mut Database, u: &str) {
    for db in [rocks, mem] {
        db.query(u).unwrap_or_else(|e| panic!("{u}: {e}"));
    }
}

#[test]
fn pooled_scans_answer_as_in_memory_through_updates_and_transactions() {
    let tmp = TempDir::new("rocks_pool");
    let mut r = Lcg(0x5eed_1a40);
    let initial = data(&mut r, 300);
    let mut rocks =
        Database::build_rocksdb_from_str("rocks", tmp.path().join("r"), &initial).unwrap();
    let mut mem = Database::build_from_str("mem", &initial).unwrap();
    check(&mut rocks, &mut mem, "initial");

    for step in 0..60 {
        let label = format!("step {step}");
        match r.below(6) {
            0 | 1 => {
                let n = 1 + r.below(8) as usize;
                update(
                    &mut rocks,
                    &mut mem,
                    &format!("INSERT DATA {{ {} }}", data(&mut r, n)),
                );
            }
            2 => {
                // Triples that may or may not be stored.
                let n = 1 + r.below(12) as usize;
                update(
                    &mut rocks,
                    &mut mem,
                    &format!("DELETE DATA {{ {} }}", data(&mut r, n)),
                );
            }
            3 => {
                // Deletion churn: a whole subject and its incoming links.
                let s = r.below(30);
                update(
                    &mut rocks,
                    &mut mem,
                    &format!("DELETE WHERE {{ <http://ex/s{s}> ?p ?o }}"),
                );
                update(
                    &mut rocks,
                    &mut mem,
                    &format!("DELETE WHERE {{ ?x <http://ex/p1> <http://ex/s{s}> }}"),
                );
            }
            _ => {
                for db in [&mut rocks, &mut mem] {
                    db.begin().unwrap();
                }
                for _ in 0..1 + r.below(3) {
                    let u = if r.below(2) == 0 {
                        format!("INSERT DATA {{ {} }}", data(&mut r, 4))
                    } else {
                        format!("DELETE WHERE {{ <http://ex/s{}> ?p ?o }}", r.below(30))
                    };
                    update(&mut rocks, &mut mem, &u);
                    // Reads inside the transaction see its writes.
                    check(
                        &mut rocks,
                        &mut mem,
                        &format!("{label}, inside a transaction"),
                    );
                }
                let commit = r.below(2) == 0;
                for db in [&mut rocks, &mut mem] {
                    if commit {
                        db.commit().unwrap();
                    } else {
                        db.rollback().unwrap();
                    }
                }
            }
        }
        check(&mut rocks, &mut mem, &label);
        if step % 7 == 6 {
            // Move the memtables to table files: the deleted keys become
            // tombstones in table files as well as in memtables.
            rocks.checkpoint().unwrap();
            check(&mut rocks, &mut mem, &format!("{label}, after a flush"));
        }
    }
}
