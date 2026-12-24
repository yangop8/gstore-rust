//! Data test: the long lists that the stores on disk keep in memory
//! (`src/store/list_cache.rs`) change no answer, whatever is written between
//! two questions.
//!
//! Two databases of one layout — the on-disk store in Stream mode, and RocksDB
//! with `--features rocksdb` — go through the same random writes (fixed
//! seeds): single updates, transactions that are committed or rolled back, with
//! questions between all of them. One keeps lists, in little room or in much;
//! the other has no room for any and so reads the store each time. Both must
//! give the same rows in the same order.

mod common;

use std::fmt::Write as _;
use std::path::Path;

use common::tmp::TempDir;
use gstore::store::{KeptListCounts, TripleSource};
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

const LAYOUTS: &[&str] = &[
    "stream",
    #[cfg(feature = "rocksdb")]
    "rocksdb",
];

/// The database of `layout` built from `data` under `scratch`, without its
/// query cache (it is keyed by the query text only).
fn open(layout: &str, data: &Path, scratch: &Path) -> Database {
    let dir = scratch.join(layout);
    let mut db = match layout {
        #[cfg(feature = "rocksdb")]
        "rocksdb" => {
            drop(Database::build_rocksdb_from_files("lists", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
        _ => {
            Database::build_disk(&dir, &[data]).unwrap();
            let stream = OpenOptions::new().with_disk_query_mode(DiskQueryMode::Stream);
            Database::open_with(&dir, &stream).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// Forget the kept lists, and give them `bytes` of room.
fn room(db: &Database, bytes: usize) {
    #[cfg(feature = "rocksdb")]
    if let Some(store) = db.backend().as_rocks() {
        return store.debug_set_list_budget(bytes);
    }
    let store = db.backend().as_disk().unwrap();
    store.debug_set_list_budget(bytes);
}

fn counts(db: &Database) -> KeptListCounts {
    #[cfg(feature = "rocksdb")]
    if let Some(store) = db.backend().as_rocks() {
        return store.kept_list_counts();
    }
    db.backend().as_disk().unwrap().kept_list_counts()
}

/// SplitMix64: a small deterministic PRNG (no dependencies).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const PREFIX: &str = "PREFIX : <http://ex/> ";
const ITEMS: usize = 4000;
const PEOPLE: usize = 600;

/// An item: a title, a year, one or two makers, an actor who often is one of
/// them, and for one in three a link. Every predicate but the last has more
/// triples than the shortest list that is kept.
fn item(rng: &mut Rng, i: usize) -> String {
    let maker = rng.below(PEOPLE);
    let actor = match rng.below(3) {
        0 => maker,
        _ => rng.below(PEOPLE),
    };
    let mut t = format!(
        ":i{i} :title \"T{i}\" ; :year {} ; :maker :p{maker} , :p{} ; :actor :p{actor} .\n",
        1950 + rng.below(60),
        rng.below(PEOPLE),
    );
    if rng.below(3) == 0 {
        writeln!(t, ":i{i} :next :i{} .", rng.below(ITEMS)).unwrap();
    }
    t
}

fn dataset(rng: &mut Rng) -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    // (In an order of their own: ids do not ascend with the numbers.)
    for i in 0..ITEMS {
        t.push_str(&item(rng, i * 7 % ITEMS));
    }
    for p in 0..PEOPLE {
        writeln!(t, ":p{p} :name \"N{}\" .", p % 90).unwrap();
    }
    t.push_str("GRAPH :g {\n");
    for i in 0..300 {
        t.push_str(&item(rng, i * 3));
    }
    t.push_str("}\n");
    t
}

/// A write: triples added, to new subjects or to old ones, or removed.
fn update(rng: &mut Rng) -> String {
    let i = rng.below(ITEMS + 200);
    let body = match rng.below(7) {
        0 => format!("INSERT DATA {{ {} }}", item(rng, i)),
        1 => format!("INSERT DATA {{ :i{i} :title \"again\" }}"),
        2 => format!("DELETE WHERE {{ :i{i} ?p ?o }}"),
        3 => format!("DELETE WHERE {{ :i{i} :maker ?o }}"),
        4 => format!("DELETE WHERE {{ ?i :year {} ; :next ?n }}", 1950 + rng.below(60)),
        5 => format!(
            "DELETE {{ ?i :actor ?a }} INSERT {{ ?i :actor :p{} }} WHERE {{ ?i :actor ?a ; :maker ?a ; :year {} }}",
            rng.below(PEOPLE),
            1950 + rng.below(60)
        ),
        _ => format!("INSERT DATA {{ GRAPH :g {{ {} }} }}", item(rng, i)),
    };
    format!("{PREFIX}{body}")
}

/// Questions that count, scan, look up, group, sort and stop early.
const QUERIES: &[&str] = &[
    "SELECT (COUNT(*) AS ?n) WHERE { ?i :maker ?p ; :actor ?p }",
    "SELECT (COUNT(DISTINCT ?i) AS ?n) (COUNT(DISTINCT ?p) AS ?m) WHERE { ?i :maker ?p ; :actor ?p }",
    "SELECT (COUNT(*) AS ?n) WHERE { ?i :title ?t ; :maker ?p ; :year ?y }",
    "SELECT ?y (COUNT(?i) AS ?n) WHERE { ?i :year ?y } GROUP BY ?y",
    "SELECT ?p (COUNT(?i) AS ?n) WHERE { ?i :maker ?p ; :year ?y FILTER(?y > 1990) } GROUP BY ?p",
    "SELECT ?i ?t WHERE { ?i :title ?t }",
    "SELECT ?i ?p WHERE { ?i :year 1977 ; :maker ?p }",
    "SELECT ?i ?t ?n WHERE { ?i :year ?y ; :title ?t ; :maker ?p . ?p :name ?n FILTER(?y < 1955) }",
    "SELECT ?t WHERE { ?i :title ?t FILTER(CONTAINS(?t, \"99\")) }",
    "SELECT ?i ?j WHERE { ?i :next ?j . ?j :next ?k . ?k :title ?t }",
    "SELECT ?i ?t WHERE { ?i :title ?t } LIMIT 5",
    "SELECT ?i ?t WHERE { ?i :title ?t ; :actor ?p } LIMIT 900",
    "SELECT ?i ?y ?t WHERE { ?i :year ?y ; :title ?t } ORDER BY DESC(?y) ?t LIMIT 6",
    "SELECT ?p WHERE { ?p :name \"N7\" FILTER NOT EXISTS { ?i :maker ?p ; :year 1960 } }",
    "SELECT ?i WHERE { GRAPH :g { ?i :maker ?p ; :actor ?p } }",
    "SELECT ?s ?p WHERE { ?s ?p :p3 }",
    "SELECT DISTINCT ?p WHERE { ?i :actor ?p }",
];

fn rows(db: &mut Database, q: &str) -> Vec<Vec<Option<String>>> {
    match db.query(&format!("{PREFIX}{q}")) {
        Ok(QueryResult::Select(rs)) => rs
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|t| t.as_ref().map(ToString::to_string))
                    .collect()
            })
            .collect(),
        other => panic!("{q}: {other:?}"),
    }
}

/// Some questions, some of them again and again, to both; and the lists of
/// the store itself.
fn compare(rng: &mut Rng, keeps: &mut Database, reads: &mut Database, state: &str) {
    let mut asked = Vec::new();
    for _ in 0..3 {
        let q = QUERIES[rng.below(QUERIES.len())];
        asked.extend([q, q]);
    }
    asked.push(asked[0]);
    for q in asked {
        let (got, want) = (rows(keeps, q), rows(reads, q));
        assert!(got == want, "{state}: {q}: {} / {}", got.len(), want.len());
    }
    let (a, b) = (keeps.backend(), reads.backend());
    for p in 0..a.num_predicates() as u32 {
        assert_eq!(a.so_by_p(p), b.so_by_p(p), "{state}: pairs of {p}");
        assert_eq!(a.objs_by_p(p), b.objs_by_p(p), "{state}: objects of {p}");
        assert_eq!(a.subs_by_p(p), b.subs_by_p(p), "{state}: subjects of {p}");
        let len = a.count_so_by_p(p);
        a.with_pairs_at_hand(p, &mut |l| assert_eq!(l.len() as u64, len));
    }
    assert_eq!(counts(reads).held, 0, "{state}");
}

#[test]
fn stores_that_keep_lists_answer_like_ones_that_do_not() {
    for (seed, layout) in LAYOUTS.iter().enumerate() {
        let dir = TempDir::new("kept_lists");
        let mut rng = Rng(77 + seed as u64);
        let data = dir.path().join("data.trig");
        std::fs::write(&data, dataset(&mut rng)).unwrap();
        for (budget, name) in [(64 << 20, "much"), (100 << 10, "little")] {
            let mut keeps = open(layout, &data, &dir.path().join(name));
            let mut reads = open(layout, &data, &dir.path().join(format!("{name}-none")));
            room(&keeps, budget);
            room(&reads, 0);
            let mut state = format!("{layout}, {name} room");
            compare(&mut rng, &mut keeps, &mut reads, &state);
            for step in 0..20 {
                let ends = rng.below(4);
                write!(state, ", {step}: {ends}").unwrap();
                let mut both = |f: &mut dyn FnMut(&mut Database)| {
                    f(&mut keeps);
                    f(&mut reads);
                };
                if ends == 0 {
                    let update = update(&mut rng);
                    both(&mut |db| {
                        db.query(&update).unwrap();
                    });
                } else {
                    both(&mut |db| db.begin().unwrap());
                    for _ in 0..2 {
                        let update = update(&mut rng);
                        keeps.query(&update).unwrap();
                        reads.query(&update).unwrap();
                        let state = format!("{state} (open)");
                        compare(&mut rng, &mut keeps, &mut reads, &state);
                    }
                    for db in [&mut keeps, &mut reads] {
                        match ends {
                            1 => db.commit().unwrap(),
                            _ => db.rollback().unwrap(),
                        }
                    }
                }
                compare(&mut rng, &mut keeps, &mut reads, &state);
            }
            let kept = counts(&keeps);
            assert!(kept.kept > 40, "{state}: {kept:?}");
            assert!(kept.bytes <= 2 * budget, "{state}: {kept:?}");
        }
    }
}
