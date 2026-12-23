//! SPARQL updates that build up and empty the disk layouts' indexes in every
//! order: statement by statement and in batches, along the keys, against them
//! and at random, in the default and in named graphs, outside and inside a
//! transaction (committed or rolled back). Enough triples that the leaves of
//! all trees split, borrow and merge. The database in memory is the oracle for
//! both disk modes, which must also hold the same data after a reopen in the
//! other mode.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::tmp::TempDir;
use gstore::{Database, OpenOptions};

mod common;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

/// The graph (`None`: the default graph) and the text of a triple.
type Statement = (Option<u8>, String);

/// Statement `i`: ids of its terms ascend with `i` when the statements are
/// inserted in order. The literals are of very different lengths, so the
/// dictionary's leaves hold few entries or many.
fn statement(i: usize) -> Statement {
    let graph = match i % 4 {
        0 | 1 => None,
        n => Some(n as u8),
    };
    let object = match i % 3 {
        0 => format!("<http://ex/thing/{:05}>", i / 5),
        1 => format!("\"{}{i}\"", "long ".repeat(i * 7 % 60)),
        _ => format!("\"{}\"", i % 11),
    };
    let subject = format!("<http://ex/thing/{:05}>", i / 3);
    (
        graph,
        format!("{subject} <http://ex/p{}> {object} .", i % 13),
    )
}

/// `INSERT DATA` or `DELETE DATA` of `statements`.
fn update(verb: &str, statements: &[Statement]) -> String {
    let mut text = format!("{verb} DATA {{\n");
    for (graph, triple) in statements {
        match graph {
            None => text.push_str(triple),
            Some(g) => text.push_str(&format!("GRAPH <http://ex/g{g}> {{ {triple} }}")),
        }
        text.push('\n');
    }
    text.push('}');
    text
}

/// Every statement of the database, read by a full scan of each graph.
fn contents(db: &mut Database) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    for q in [
        "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
    ] {
        let rows = db.select(q).unwrap();
        for row in &rows.rows {
            assert!(all.insert(format!("{row:?}")), "twice: {row:?}");
        }
    }
    all
}

/// Look-ups that read the other two orders of the default graph's indexes.
fn lookups(db: &mut Database) -> Vec<BTreeSet<String>> {
    [
        "SELECT ?s ?o WHERE { ?s <http://ex/p5> ?o }",
        "SELECT ?s ?p WHERE { ?s ?p \"7\" }",
        "SELECT ?s ?t WHERE { ?s <http://ex/p0> ?t . ?t ?p ?o }",
    ]
    .iter()
    .map(|q| {
        let rows = db.select(q).unwrap();
        rows.rows.iter().map(|r| format!("{r:?}")).collect()
    })
    .collect()
}

#[test]
fn updates_in_every_order_leave_the_same_data_in_every_layout() {
    const N: usize = 2400;
    let tmp = TempDir::new("update_order");
    let mut rng = Rng(0x5EED_0F0D);
    let empty = tmp.join("empty.nt");
    std::fs::write(&empty, "").unwrap();
    let dirs: [PathBuf; 2] = ["stream.db", "mat.db"].map(|name| tmp.join(name));
    for dir in &dirs {
        Database::build_disk(dir, &[&empty]).unwrap();
    }
    let open = |dir: &Path, stream: bool| {
        let options = if stream {
            OpenOptions::stream()
        } else {
            OpenOptions::materialize()
        };
        Database::open_with(dir, &options).unwrap()
    };
    let mut dbs = vec![
        Database::new("mem"),
        open(&dirs[0], true),
        open(&dirs[1], false),
    ];
    // Fill and empty the database in every pair of orders. Every phase leaves
    // some statements behind for the next one to run into.
    let orders = ["ascending", "descending", "random"];
    let phases = orders
        .iter()
        .flat_map(|fill| orders.iter().map(move |drain| (*fill, *drain)));
    let mut stored = 0;
    for (round, (fill, drain)) in phases.enumerate() {
        for (verb, order) in [("INSERT", fill), ("DELETE", drain)] {
            let mut ids: Vec<usize> = (0..N).filter(|_| rng.below(20) != 0).collect();
            match order {
                "ascending" => {}
                "descending" => ids.reverse(),
                _ => rng.shuffle(&mut ids),
            }
            let statements: Vec<Statement> = ids.into_iter().map(statement).collect();
            // One statement an update for a while, then batches.
            let (single, batched) = statements.split_at(40);
            let updates: Vec<String> = single
                .chunks(1)
                .chain(batched.chunks(1 + rng.below(700)))
                .map(|chunk| update(verb, chunk))
                .collect();
            // Every other round in a transaction; now and then one that is
            // rolled back first and must leave no trace.
            let in_transaction = round % 2 == 1;
            let rolled_back_first = round % 4 == 3;
            let what = format!("round {round}: {verb} {order}");
            let mut states = Vec::new();
            for db in &mut dbs {
                if rolled_back_first {
                    let before = contents(db);
                    db.begin().unwrap();
                    for u in &updates {
                        db.query(u).unwrap();
                    }
                    db.rollback().unwrap();
                    assert_eq!(contents(db), before, "{what}: rolled back");
                }
                if in_transaction {
                    db.begin().unwrap();
                }
                for u in &updates {
                    db.query(u).unwrap();
                }
                if in_transaction {
                    db.commit().unwrap();
                }
                states.push((contents(db), lookups(db), db.triple_num()));
            }
            assert!(states[1] == states[0], "{what}: Stream mode");
            assert!(states[2] == states[0], "{what}: Materialize mode");
            stored = stored.max(states[0].0.len());
        }
        // Each store read back in the other mode.
        let want = contents(&mut dbs[0]);
        dbs.truncate(1);
        let stream_first = round % 2 == 0;
        for (dir, stream) in [(&dirs[0], !stream_first), (&dirs[1], stream_first)] {
            let mut db = open(dir, stream);
            assert!(contents(&mut db) == want, "round {round}: reopened");
            dbs.push(db);
        }
        if dbs[1].disk_query_mode() != Some(gstore::DiskQueryMode::Stream) {
            dbs.swap(1, 2);
        }
    }
    assert!(stored > N * 9 / 10, "{stored}: the statements are distinct");
}
