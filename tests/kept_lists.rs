//! Data test: the long lists that the stores on disk keep in memory
//! (`src/store/list_cache.rs`) change no answer, whatever is written between
//! two questions.
//!
//! Two databases of one layout — the on-disk store in Stream mode, and RocksDB
//! with `--features rocksdb` — go through the same random writes (fixed
//! seeds): single updates, transactions that are committed or rolled back, with
//! questions between all of them. One keeps lists, in little room or in much;
//! the other has no room for any and so reads the store each time. Both must
//! give the same rows in the same order. So must two whose page caches differ,
//! which decides how a list is read.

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

/// Whether the pages of a predicate go through the page cache or past it, as
/// those of one that is long for the cache do, changes no answer: neither what is
/// asked first, of a store just opened, nor what is asked between writes, in a
/// transaction or not.
#[test]
fn a_small_page_cache_changes_no_answer() {
    let dir = TempDir::new("kept_lists_pages");
    let mut rng = Rng(5);
    let data = dir.path().join("data.trig");
    std::fs::write(&data, dataset(&mut rng)).unwrap();
    let stores = ["small", "large"].map(|name| dir.path().join(name));
    for store in &stores {
        Database::build_disk(store, &[&data]).unwrap();
    }
    // (The longest predicate has 8000 triples, on 35 pages.)
    let open = |keep: usize| {
        [16, 4096].map(|pages| {
            let options = OpenOptions::new()
                .with_disk_query_mode(DiskQueryMode::Stream)
                .with_disk_cache_pages(pages);
            let store = &stores[usize::from(pages > 16)];
            let mut db = Database::open_with(store, &options).unwrap();
            db.set_query_cache_size(0);
            room(&db, keep);
            db
        })
    };
    for q in QUERIES {
        let [mut small, mut large] = open(64 << 20);
        for run in 0..2 {
            let (got, want) = (rows(&mut small, q), rows(&mut large, q));
            assert!(got == want, "{q}, run {run}: {}/{}", got.len(), want.len());
        }
    }
    let [mut small, mut large] = open(0);
    for step in 0..24 {
        let ends = step % 3;
        if ends > 0 {
            small.begin().unwrap();
            large.begin().unwrap();
        }
        let update = update(&mut rng);
        small.query(&update).unwrap();
        large.query(&update).unwrap();
        for part in 0..2 {
            for _ in 0..3 {
                let q = QUERIES[rng.below(QUERIES.len())];
                let (got, want) = (rows(&mut small, q), rows(&mut large, q));
                assert!(got == want, "{step}.{part}: {q}");
            }
            for db in [&mut small, &mut large] {
                match ends {
                    1 if part == 0 => db.commit().unwrap(),
                    2 if part == 0 => db.rollback().unwrap(),
                    _ => {}
                }
            }
        }
        for p in 0..small.backend().num_predicates() as u32 {
            let (a, b) = (small.backend(), large.backend());
            assert_eq!(a.subs_by_p(p), b.subs_by_p(p), "{step}: {p}");
            assert_eq!(a.objs_by_p(p), b.objs_by_p(p), "{step}: {p}");
        }
    }
}

/// Twelve thousand things, more than enough for a list to be kept, with ids far
/// apart: a label each, something they are made of and something they are seen
/// with (the same for one in four), a note, which is a literal, and three tags.
/// One in a hundred is picked, one in sixty is liked, and one in twenty is loved.
fn things() -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for x in 0..3000 {
        writeln!(t, ":x{x} :name \"N{x:04}\" .").unwrap();
    }
    for i in 0..12_000 {
        let made = i * 7 % 3000;
        let seen = if i % 4 == 0 {
            made
        } else {
            (made + 1 + i) % 3000
        };
        write!(t, ":i{i} :label \"L{i}\" ; :note \"n{}\" ; ", i % 50).unwrap();
        writeln!(t, ":made :x{made} ; :seen :x{seen} .").unwrap();
        writeln!(
            t,
            ":i{i} :tag :x{}, :x{}, :x{} .",
            i % 7,
            i % 9 + 7,
            i % 4 + 16
        )
        .unwrap();
        if i % 20 == 3 {
            writeln!(t, ":i{i} :love :yes .").unwrap();
        }
        if i % 100 == 0 {
            writeln!(t, ":i{i} :pick :yes .").unwrap();
        }
        if i % 60 == 1 {
            writeln!(t, ":i{i} :like :yes .").unwrap();
        }
    }
    t
}

/// The labels, and the notes, of the picked: a quarter of what the list of all
/// of them costs is spent on looking them up.
const LABELS: &str = "SELECT ?i ?l WHERE { ?i :pick :yes ; :label ?l }";
const NOTES: &str = "SELECT ?i ?l WHERE { ?i :pick :yes ; :note ?l }";
/// The labels of the liked, and the tags of the loved: a little more than two
/// fifths of what the list costs.
const LIKED: &str = "SELECT ?i ?l WHERE { ?i :like :yes ; :label ?l }";
const LOVED: &str = "SELECT ?i ?l WHERE { ?i :love :yes ; :tag ?l }";
/// Counted in a walk through the two predicates in the order of their objects:
/// that is sooner done than reading both lists, but not than going through them.
const SHARED: &str = "SELECT (COUNT(*) AS ?n) WHERE { ?i :made ?x ; :seen ?x }";
/// Such a walk is over at once: no thing is made of a literal.
const APART: &str = "SELECT (COUNT(*) AS ?n) WHERE { ?i :made ?x ; :note ?x }";

/// How many long lists each of `queries` reads.
fn reads<const N: usize>(db: &mut Database, queries: [&str; N]) -> [u64; N] {
    queries.map(|q| {
        let before = counts(db).read;
        assert!(!rows(db, q).is_empty());
        counts(db).read - before
    })
}

/// The database of `layout` over [`things`].
fn with_things(layout: &str, dir: &Path) -> Database {
    let data = dir.join("data.trig");
    std::fs::write(&data, things()).unwrap();
    open(layout, &data, dir)
}

/// A query that does without a list pays for it: asked again and again it reads
/// each list once, before long, and none from then on. One that costs little
/// without them never reads any; on the on-disk store, whose look-ups are quick,
/// only one that costs two fifths of what the list does or more reads it, but
/// that one the second or third time.
#[test]
fn queries_that_come_again_buy_their_lists_once() {
    for layout in LAYOUTS {
        let dir = TempDir::new("kept_lists_rent");
        let mut db = with_things(layout, dir.path());
        for (q, lists, on_disk) in [
            (LABELS, 1, 0),
            (NOTES, 1, 0),
            // (The labels were read with their subjects, the first time: there is
            // one for each. Of the tags there are more.)
            (LIKED, 1, 0),
            (LOVED, 1, 1),
            (SHARED, 2, 0),
            (APART, 0, 0),
        ] {
            room(&db, 64 << 20);
            let lists = if *layout == "rocksdb" { lists } else { on_disk };
            // (The first one reads what its seeds are made of.)
            reads(&mut db, [q]);
            let read = reads(&mut db, [q; 12]);
            let bought: Vec<usize> = (0..12).filter(|&i| read[i] > 0).collect();
            let want = usize::from(lists > 0);
            assert_eq!(bought.len(), want, "{layout}, {q}: {read:?}");
            assert_eq!(read.iter().sum::<u64>(), lists, "{layout}, {q}: {read:?}");
            assert!(bought.iter().all(|&i| i < 5), "{layout}, {q}: {read:?}");
        }
    }
}

/// Queries that take turns come to rest, whether their lists have room together
/// or not: they do not push out each other's again and again. (With one of its
/// two lists at hand, [`SHARED`] is counted sooner by reading the other one each
/// time than in the walk, where that is as dear as on RocksDB: that is no loss.)
#[test]
fn queries_in_turn_come_to_rest() {
    for layout in LAYOUTS {
        let dir = TempDir::new("kept_lists_turns");
        let mut db = with_things(layout, dir.path());
        for lists in [4, 3, 2, 1] {
            // (A list has 12,000 pairs.)
            room(&db, lists * (96 << 10) + (4 << 10));
            let mut read = Vec::new();
            for _ in 0..60 {
                read.push(reads(&mut db, [LABELS, SHARED, NOTES, APART]));
            }
            for &[labels, shared, notes, apart] in &read[6..] {
                let what = format!("{layout}, room for {lists}: {read:?}");
                assert_eq!([labels, notes, apart], [0; 3], "{what}");
                let most = u64::from(*layout == "rocksdb" && lists == 1);
                assert!(shared <= most, "{what}");
            }
        }
    }
}

/// Where the store changes before each query, none buys a list that is gone
/// before it is of use; where it changes after every few, which would each time
/// just have paid for one, they soon stop to. But a list that is worth it each
/// time is bought each time.
#[test]
fn no_list_is_bought_for_the_next_write() {
    for layout in LAYOUTS {
        let dir = TempDir::new("kept_lists_writes");
        let mut db = with_things(layout, dir.path());
        // (The walk of the count, dearer on RocksDB, has paid for its two lists
        // there when it is made a second time, and else a fifth time.)
        let walks = if *layout == "rocksdb" { 3 } else { 6 };
        for (q, every, least, most) in [
            (LABELS, 1, 0, 0),
            (LABELS, 3, 0, 4),
            (SHARED, walks, 0, 6),
            (LIKED, 4, 40, 40),
        ] {
            room(&db, 64 << 20);
            let mut bought = 0;
            for write in 0..40 {
                let new = format!("{PREFIX}INSERT DATA {{ :new{every} :is {write} }}");
                db.query(&new).unwrap();
                // (What the first one reads are the lists of its seeds.)
                let first = reads(&mut db, [q])[0];
                if every == 1 {
                    let seeds = first;
                    db.query(&new.replace(":is", ":was")).unwrap();
                    assert_eq!(reads(&mut db, [q]), [seeds], "{layout}, {write}");
                }
                for _ in 1..every {
                    bought += reads(&mut db, [q])[0];
                }
            }
            let range = least..=most;
            assert!(
                range.contains(&bought),
                "{layout}, {q}, every {every}: {bought}"
            );
        }
    }
}

/// Queries of which none would ever read a list, as each does without it for
/// less, make it together: none of them reads it, and before long it is there. It
/// is made once, and no work is done on lists from then on. (On RocksDB they read
/// it.)
#[test]
fn queries_that_do_without_a_list_make_it_in_pieces() {
    for layout in LAYOUTS {
        let dir = TempDir::new("kept_lists_pieces");
        let mut db = with_things(layout, dir.path());
        for (queries, lists) in [
            (&[LABELS][..], 1),
            (&[NOTES, LABELS], 2),
            // (The last one reads the notes with their subjects at once.)
            (&[NOTES, LABELS, APART], 1),
        ] {
            room(&db, 64 << 20);
            let first: Vec<_> = queries.iter().map(|q| rows(&mut db, q)).collect();
            let before = counts(&db);
            // (A piece is shorter where the file is slow.)
            for turn in 0..1000 {
                for (q, first) in queries.iter().zip(&first) {
                    assert!(rows(&mut db, q) == *first, "{layout}, {turn}: {q}");
                }
                let now = counts(&db);
                if now.made + now.read - before.read == lists {
                    break;
                }
                assert!(now.making <= 1, "{layout}: {now:?}");
            }
            let made = counts(&db);
            if *layout == "rocksdb" {
                assert_eq!((made.pieces, made.steps, made.made), (0, 0, 0));
                continue;
            }
            assert_eq!((made.made, made.read), (lists, before.read), "{made:?}");
            assert_eq!((made.making, made.given_up, made.failed), (0, 0, 0));
            // Three to read each pair, three for each of two passes to sort them,
            // and one for the memory.
            assert!(made.steps <= lists * 12_000 * 11, "{made:?}");
            assert!(made.pieces > 2 * lists, "{made:?}");
            for (q, first) in queries.iter().zip(&first) {
                for _ in 0..5 {
                    assert!(rows(&mut db, q) == *first, "{q}");
                }
            }
            let after = counts(&db);
            assert_eq!((after.pieces, after.steps), (made.pieces, made.steps));
        }
    }
}

/// Where the store changes each time before a list is made, little is done on
/// it: it is begun later the next time, until that is after the change.
#[test]
fn few_lists_are_made_in_vain() {
    let dir = TempDir::new("kept_lists_vain");
    let mut db = with_things("stream", dir.path());
    // It is worth beginning after four runs, and made after ten more.
    for (every, begun) in [(3, 0), (6, 1), (8, 1), (20, 2)] {
        room(&db, 64 << 20);
        for write in 0..30 {
            let new = format!("{PREFIX}INSERT DATA {{ :new{every} :is {write} }}");
            db.query(&new).unwrap();
            for _ in 0..every {
                assert_eq!(rows(&mut db, LABELS).len(), 120);
            }
        }
        let now = counts(&db);
        assert_eq!(now.failed, 0);
        let (made, vain) = (now.made, now.given_up);
        assert!(vain <= begun && made <= 30, "every {every}: {now:?}");
        assert!(
            now.steps <= (made + vain) * 12_000 * 11,
            "every {every}: {now:?}"
        );
    }
}
