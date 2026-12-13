//! `gadd` / `gsub` open an on-disk database in Stream mode (Materialize mode
//! with `GSTORE_DISK_QUERY_MODE=memory`).
//!
//! * A randomized equivalence: the same random batches of inserts and
//!   removals — default-graph triples and named-graph quads mixed in one
//!   batch, terms new and old, duplicates, absent statements, ids freed and
//!   reused — applied with `insert_sources` / `remove_sources` (the calls
//!   `gadd` / `gsub` make) to an in-memory database and to on-disk databases
//!   opened in Stream and in Materialize mode leave the same statements and
//!   report the same counts, every batch; the on-disk ones, reopened in the
//!   other mode, hold the same and answer the same queries (VS-tree
//!   included). Statements are compared as text: the two modes may number
//!   new terms differently. Blank nodes are left out (each file is its own
//!   blank-node scope, whose labels the database chooses).
//! * The binaries: `gadd` and `gsub` open in Stream mode by default and in
//!   Materialize mode on request — observed through the VS-tree, which a
//!   Materialize-mode open rebuilds when stale and a Stream-mode open does
//!   not — and they mark the VS-tree stale only when the default graph
//!   changes.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use common::tmp::TempDir;
use gstore::parser::import::{self, ImportOptions, ImportReport};
use gstore::{Database, DiskQueryMode, OpenOptions};

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One random statement as an N-Quads line (no blank nodes).
fn random_statement(rng: &mut Rng) -> String {
    let s = format!("<http://ex/s{}>", rng.below(9));
    let p = format!("<http://ex/p{}>", rng.below(5));
    let o = match rng.below(5) {
        0 | 1 => format!("<http://ex/s{}>", rng.below(9)),
        2 => format!("\"v{}\"", rng.below(6)),
        3 => format!("\"v{}\"@en", rng.below(3)),
        _ => format!(
            "\"{}\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            rng.below(4)
        ),
    };
    match rng.below(3) {
        0 => format!("{s} {p} {o} <http://ex/g{}> .", rng.below(3)),
        _ => format!("{s} {p} {o} ."),
    }
}

/// The statements of `db` as sorted text: default-graph triples, then quads.
fn state(db: &mut Database) -> Vec<String> {
    let cell = |c: &Option<String>| c.clone().unwrap_or_default();
    let mut out: Vec<String> = db
        .select("SELECT ?s ?p ?o WHERE { ?s ?p ?o }")
        .unwrap()
        .rows
        .iter()
        .map(|r| format!("{} {} {}", cell(&r[0]), cell(&r[1]), cell(&r[2])))
        .collect();
    out.extend(
        db.select("SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }")
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} @ {}",
                    cell(&r[1]),
                    cell(&r[2]),
                    cell(&r[3]),
                    cell(&r[0])
                )
            }),
    );
    out.sort();
    out
}

/// Sorted rows of `q` on `db`.
fn rows(db: &mut Database, q: &str) -> Vec<Vec<Option<String>>> {
    let mut r = db.select(q).unwrap().rows;
    r.sort();
    r
}

/// Queries whose plans use the VS-tree where it is valid (subject stars,
/// an object join, a named graph) — the same answers on every database.
const QUERIES: &[&str] = &[
    "SELECT ?x ?a ?b WHERE { ?x <http://ex/p0> ?a . ?x <http://ex/p1> ?b }",
    "SELECT ?x WHERE { ?x <http://ex/p2> <http://ex/s3> . ?x <http://ex/p3> ?y . ?y <http://ex/p4> ?z }",
    "SELECT ?g ?x WHERE { GRAPH ?g { ?x <http://ex/p0> ?o } }",
    "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
];

/// Apply one batch file to `db` as `gadd` (insert) or `gsub` (remove) does;
/// returns the statements applied and the import report.
fn apply(db: &mut Database, insert: bool, file: &Path) -> (u64, ImportReport) {
    let sources = import::sources_from_paths(&[file]).unwrap();
    let mut applied = 0u64;
    let report = if insert {
        db.insert_sources(&sources, &ImportOptions::tolerant(), &mut (), &mut applied)
    } else {
        let opts = ImportOptions::tolerant().for_removal();
        db.remove_sources(&sources, &opts, &mut (), &mut applied)
    }
    .unwrap();
    (applied, report)
}

#[test]
fn stream_materialize_and_memory_apply_the_same_random_updates() {
    for seed in [0x9E37_79B9_7F4A_7C15u64, 7, 0xDEAD_BEEF, 42] {
        let tmp = TempDir::new("gadd_gsub_equiv");
        let mut rng = Rng(seed);
        // The base: a few random statements in every database.
        let base: Vec<String> = (0..20).map(|_| random_statement(&mut rng)).collect();
        let base_file = tmp.join("base.nq");
        fs::write(&base_file, base.join("\n") + "\n").unwrap();
        let (stream_dir, mat_dir) = (tmp.join("stream.db"), tmp.join("mat.db"));
        Database::build_disk(&stream_dir, &[&base_file]).unwrap();
        Database::build_disk(&mat_dir, &[&base_file]).unwrap();
        let mut mem = Database::build_from_files("mem", &[&base_file]).unwrap();
        let mut stream = Database::open_with(&stream_dir, &OpenOptions::stream()).unwrap();
        let mut mat = Database::open_with(&mat_dir, &OpenOptions::materialize()).unwrap();
        assert_eq!(stream.disk_query_mode(), Some(DiskQueryMode::Stream));
        assert_eq!(mat.disk_query_mode(), Some(DiskQueryMode::Materialize));

        // The oracle: the statements present, as N-Quads lines.
        let mut model: BTreeSet<String> = base.iter().cloned().collect();
        for round in 0..15 {
            let insert = rng.below(5) < 3;
            let n = 1 + rng.below(25) as usize;
            let present: Vec<String> = model.iter().cloned().collect();
            let batch: Vec<String> = (0..n)
                .map(|_| {
                    if !insert && !present.is_empty() && rng.below(2) == 0 {
                        present[rng.below(present.len() as u64) as usize].clone()
                    } else {
                        random_statement(&mut rng)
                    }
                })
                .collect();
            let expected = batch
                .iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|l| model.contains(*l) != insert)
                .count() as u64;
            for l in &batch {
                if insert {
                    model.insert(l.clone());
                } else {
                    model.remove(l);
                }
            }
            let file = tmp.join(format!("batch{round}.nq"));
            fs::write(&file, batch.join("\n") + "\n").unwrap();
            let what = format!(
                "seed {seed:#x}, round {round} ({})",
                if insert { "insert" } else { "remove" }
            );
            let in_mem = apply(&mut mem, insert, &file);
            let in_stream = apply(&mut stream, insert, &file);
            let in_mat = apply(&mut mat, insert, &file);
            assert_eq!(in_mem.0, expected, "{what}: statements applied");
            assert_eq!(in_stream, in_mem, "{what}: Stream mode");
            assert_eq!(in_mat, in_mem, "{what}: Materialize mode");
            // gadd / gsub save after the batch (a commit point on disk).
            stream.save(&stream_dir).unwrap();
            mat.save(&mat_dir).unwrap();
            let want = state(&mut mem);
            assert_eq!(want.len(), model.len(), "{what}: the in-memory database");
            assert_eq!(state(&mut stream), want, "{what}: Stream mode");
            assert_eq!(state(&mut mat), want, "{what}: Materialize mode");
            assert_eq!(stream.triple_num(), mem.triple_num(), "{what}");
            assert_eq!(mat.triple_num(), mem.triple_num(), "{what}");
        }
        let answers: Vec<_> = QUERIES.iter().map(|q| rows(&mut mem, q)).collect();
        for (q, want) in QUERIES.iter().zip(&answers) {
            assert_eq!(&rows(&mut stream, q), want, "seed {seed:#x}, Stream: {q}");
            assert_eq!(&rows(&mut mat, q), want, "seed {seed:#x}, Materialize: {q}");
        }
        // What each wrote persists, read back in the other mode (and with
        // the VS-tree rebuilt where an update made it stale).
        drop((stream, mat));
        let reopened = [
            (&stream_dir, OpenOptions::materialize()),
            (&mat_dir, OpenOptions::stream().with_vstree_on_open(true)),
            (&mat_dir, OpenOptions::stream()),
        ];
        let want = state(&mut mem);
        for (dir, options) in reopened {
            let mut db = Database::open_with(dir, &options).unwrap();
            let what = format!("seed {seed:#x}, {} reopened {options:?}", dir.display());
            assert_eq!(state(&mut db), want, "{what}");
            for (q, want) in QUERIES.iter().zip(&answers) {
                assert_eq!(&rows(&mut db, q), want, "{what}: {q}");
            }
        }
    }
}

/// Run a tool; its standard output. `mode` sets `GSTORE_DISK_QUERY_MODE`,
/// `None` leaves it unset (whatever the test run has set).
fn run(bin: &str, mode: Option<&str>, args: &[&str]) -> String {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_remove("GSTORE_DISK_QUERY_MODE")
        .env_remove("GSTORE_VSTREE_ON_OPEN");
    if let Some(m) = mode {
        cmd.env("GSTORE_DISK_QUERY_MODE", m);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{bin} {args:?} ({mode:?}) failed: {out:?}"
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Whether a Stream-mode open of `dir` may use its VS-tree: the persisted
/// `vstree.kv` is fresh (a Stream-mode open does not rebuild a stale one).
fn vstree_fresh(dir: &Path) -> bool {
    let db = Database::open_with(dir, &OpenOptions::stream()).unwrap();
    db.stats().index_valid
}

#[test]
fn gadd_and_gsub_open_in_stream_mode_unless_asked_for_materialize() {
    let tmp = TempDir::new("gadd_gsub_mode");
    let file = |name: &str, text: &str| {
        let p = tmp.join(name);
        fs::write(&p, text).unwrap();
        p.to_str().unwrap().to_string()
    };
    let base = file(
        "base.nt",
        "<http://ex/a> <http://ex/p> <http://ex/b> .\n<http://ex/b> <http://ex/p> <http://ex/c> .\n",
    );
    let default_triple = file(
        "default.nt",
        "<http://ex/c> <http://ex/p> <http://ex/a> .\n",
    );
    let quad1 = file(
        "q1.nq",
        "<http://ex/a> <http://ex/q> \"x\" <http://ex/g> .\n",
    );
    let quad2 = file(
        "q2.nq",
        "<http://ex/b> <http://ex/q> \"y\" <http://ex/g> .\n",
    );
    let quad3 = file(
        "q3.nq",
        "<http://ex/c> <http://ex/q> \"z\" <http://ex/g> .\n",
    );
    let name = tmp.join("t");
    let name = name.to_str().unwrap();
    let dir = format!("{name}.db");
    let dir = Path::new(&dir);
    let (gbuild, gadd, gsub) = (
        env!("CARGO_BIN_EXE_gbuild"),
        env!("CARGO_BIN_EXE_gadd"),
        env!("CARGO_BIN_EXE_gsub"),
    );

    run(gbuild, None, &["--disk", name, &base]);
    assert!(vstree_fresh(dir), "a bulk build writes a fresh VS-tree");

    // A default-graph insert makes the VS-tree stale.
    let out = run(gadd, None, &[name, &default_triple]);
    assert!(out.contains("Added 1 new triple(s)"), "{out}");
    assert!(!vstree_fresh(dir));
    // Stream mode by default: the open leaves the stale tree alone, and a
    // named-graph insert does not touch it.
    let out = run(gadd, None, &[name, &quad1]);
    assert!(out.contains("Added 1 new triple(s)"), "{out}");
    assert!(!vstree_fresh(dir), "gadd opened in Materialize mode");
    // Materialize mode on request: the open rebuilds the stale tree, and a
    // named-graph insert leaves it fresh.
    let out = run(gadd, Some("memory"), &[name, &quad2]);
    assert!(out.contains("Added 1 new triple(s)"), "{out}");
    assert!(vstree_fresh(dir), "gadd did not open in Materialize mode");
    // Stream mode spelled out, a named-graph insert: still fresh.
    run(gadd, Some("stream"), &[name, &quad3]);
    assert!(vstree_fresh(dir));

    // gsub: a named-graph removal keeps the tree fresh, a default-graph one
    // makes it stale; Stream mode by default leaves it stale, Materialize
    // mode rebuilds it.
    let out = run(gsub, None, &[name, &quad3]);
    assert!(out.contains("Removed 1 triple(s)"), "{out}");
    assert!(vstree_fresh(dir));
    let out = run(gsub, None, &[name, &default_triple]);
    assert!(out.contains("Removed 1 triple(s)"), "{out}");
    assert!(!vstree_fresh(dir));
    run(gsub, None, &[name, &quad2]);
    assert!(!vstree_fresh(dir), "gsub opened in Materialize mode");
    run(gsub, Some("memory"), &[name, &quad1]);
    assert!(vstree_fresh(dir), "gsub did not open in Materialize mode");

    // What is left: the base, nothing in the named graph.
    let mut db = Database::open_with(dir, &OpenOptions::materialize()).unwrap();
    assert_eq!(
        state(&mut db),
        [
            "<http://ex/a> <http://ex/p> <http://ex/b>",
            "<http://ex/b> <http://ex/p> <http://ex/c>",
        ]
    );
}
