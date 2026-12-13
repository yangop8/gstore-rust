//! Stream-mode dictionary and computed terms: a value a query computes
//! (`BIND`, `VALUES`, `IRI(...)`) that is no stored term is looked up in the
//! out-of-core dictionary like a stored one, and the dictionary remembers
//! such absent keys (its absent-key cache, valid only while no page
//! changes). Here every such query answers as on an in-memory database
//! while the terms it computes become stored ones and stop being stored —
//! through auto-commit writes, committed and rolled-back transactions and
//! id reclamation — each query asked several times in a row so that the
//! later askings are answered from the caches.

mod common;

use common::tmp::TempDir;
use gstore::query::QueryResult;
use gstore::{Database, DiskQueryMode, OpenOptions};

/// Subjects `s0..s19` with value `"v<i>"` for even `i` and a number each.
fn base() -> String {
    let mut nt = String::new();
    for i in 0..20 {
        if i % 2 == 0 {
            nt.push_str(&format!("<http://ex/s{i}> <http://ex/val> \"v{i}\" .\n"));
        }
        nt.push_str(&format!(
            "<http://ex/s{i}> <http://ex/num> \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n"
        ));
    }
    nt
}

/// Queries that join a computed term with stored ones by id, each with a
/// total order.
const QUERIES: &[&str] = &[
    // A computed literal per row, joined with a pattern.
    "SELECT ?n ?s WHERE { VALUES ?n { 0 1 2 3 4 5 21 22 23 30 31 } \
     BIND(CONCAT(\"v\", STR(?n)) AS ?k) ?s <http://ex/val> ?k } ORDER BY ?n ?s",
    // A computed literal from stored data, joined again.
    "SELECT ?s ?t WHERE { ?s <http://ex/num> ?n . BIND(CONCAT(\"w\", STR(?n)) AS ?k) \
     ?t <http://ex/val> ?k } ORDER BY ?s ?t",
    // A computed IRI (the entity space).
    "SELECT ?n ?v WHERE { VALUES ?n { 3 7 40 41 } \
     BIND(IRI(CONCAT(\"http://ex/s\", STR(?n))) AS ?x) ?x <http://ex/val> ?v } ORDER BY ?n ?v",
    // Computed values that stay computed: in the answer as they are.
    "SELECT ?s ?k WHERE { ?s <http://ex/num> ?n FILTER(?n < 4) \
     BIND(CONCAT(\"v\", STR(?n + 100)) AS ?k) } ORDER BY ?s",
    // EXISTS over a computed key.
    "SELECT ?s WHERE { ?s <http://ex/num> ?n \
     FILTER EXISTS { ?t <http://ex/val> ?k FILTER(?k = CONCAT(\"v\", STR(?n))) } } ORDER BY ?s",
];

fn rows(db: &mut Database, q: &str) -> Vec<Vec<Option<String>>> {
    match db.query(q).unwrap_or_else(|e| panic!("{q}: {e}")) {
        QueryResult::Select(rs) => rs.rows,
        other => panic!("{q}: {other:?}"),
    }
}

/// Every query, three times on `stream`, answers as on `mem`.
fn same_answers(stream: &mut Database, mem: &mut Database, step: &str) {
    for q in QUERIES {
        let want = rows(mem, q);
        for round in 0..3 {
            assert_eq!(rows(stream, q), want, "{step}, round {round}: {q}");
        }
    }
}

fn update(dbs: [&mut Database; 2], u: &str) {
    for db in dbs {
        db.query(u).unwrap_or_else(|e| panic!("{u}: {e}"));
    }
}

#[test]
fn computed_terms_answer_as_in_memory_across_writes_commits_and_rollbacks() {
    let tmp = TempDir::new("stream_absent");
    let src = tmp.path().join("base.nt");
    std::fs::write(&src, base()).unwrap();
    let dir = tmp.path().join("d.db");
    Database::build_disk(&dir, &[&src]).unwrap();
    let mut stream = Database::open_with(
        &dir,
        &OpenOptions::new().with_disk_query_mode(DiskQueryMode::Stream),
    )
    .unwrap();
    assert_eq!(stream.disk_query_mode(), Some(DiskQueryMode::Stream));
    let mut mem = Database::build_from_str("mem", &base()).unwrap();
    same_answers(&mut stream, &mut mem, "base");

    // Auto-commit writes make computed values stored terms.
    update(
        [&mut stream, &mut mem],
        "INSERT DATA { <http://ex/s1> <http://ex/val> \"v1\" . <http://ex/s3> <http://ex/val> \"v23\" . \
         <http://ex/s5> <http://ex/val> \"w5\" . <http://ex/s41> <http://ex/val> \"v41\" }",
    );
    same_answers(&mut stream, &mut mem, "after INSERT DATA");

    // A rolled-back transaction: its writes are seen inside it, not after.
    for db in [&mut stream, &mut mem] {
        db.begin().unwrap();
    }
    update(
        [&mut stream, &mut mem],
        "INSERT DATA { <http://ex/s7> <http://ex/val> \"v31\" . <http://ex/s9> <http://ex/val> \"w9\" . \
         <http://ex/s40> <http://ex/val> \"v40\" }",
    );
    same_answers(&mut stream, &mut mem, "inside a transaction");
    for db in [&mut stream, &mut mem] {
        db.rollback().unwrap();
    }
    same_answers(&mut stream, &mut mem, "after the rollback");

    // A committed one.
    for db in [&mut stream, &mut mem] {
        db.begin().unwrap();
    }
    update(
        [&mut stream, &mut mem],
        "INSERT DATA { <http://ex/s7> <http://ex/val> \"v31\" . <http://ex/s11> <http://ex/val> \"w11\" }",
    );
    same_answers(&mut stream, &mut mem, "inside the second transaction");
    for db in [&mut stream, &mut mem] {
        db.commit().unwrap();
    }
    same_answers(&mut stream, &mut mem, "after the commit");

    // Terms that stop being stored, and are freed, then come back.
    update(
        [&mut stream, &mut mem],
        "DELETE DATA { <http://ex/s1> <http://ex/val> \"v1\" . <http://ex/s5> <http://ex/val> \"w5\" . \
         <http://ex/s41> <http://ex/val> \"v41\" }",
    );
    same_answers(&mut stream, &mut mem, "after DELETE DATA");
    for db in [&mut stream, &mut mem] {
        db.reclaim_unused().unwrap();
    }
    same_answers(&mut stream, &mut mem, "after reclaiming the ids");
    update(
        [&mut stream, &mut mem],
        "INSERT DATA { <http://ex/s1> <http://ex/val> \"v1\" . <http://ex/s13> <http://ex/val> \"w13\" }",
    );
    same_answers(&mut stream, &mut mem, "after inserting them again");
}
