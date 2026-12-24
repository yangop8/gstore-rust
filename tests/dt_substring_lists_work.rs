//! The work of substring FILTERs over a large dictionary
//! (`src/query/substrings.rs`), by counters: the first three questions read
//! the dictionary once each, the fourth builds an index, and a filter that
//! can do without a list asks for none, for as long as that costs less. What
//! is kept across queries is bounded, and goes with the dictionary state it is
//! for.
//!
//! A test hook ([`substring_scans_on_this_thread`]) lets the small databases
//! of these tests take the way of large ones; the scans are counted per
//! thread ([`substring_scans`]) and per query ([`EvalStats`]).
//!
//! That the answers and their order are those an index gives:
//! `tests/dt_substring_lists.rs`.
//!
//! [`EvalStats`]: gstore::query::engine::EvalStats

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use gstore::kvstore::string_index::build_hook;
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    string_index_builds, substring_scans, substring_scans_on_this_thread, EvalStats,
    SubstringScansGuard,
};
use gstore::query::Evaluator;
use gstore::{ConcurrentDb, Database, GStoreError, QueryResult, Term, Triple};

/// How long anything here may take before the test is declared hung.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// The build hook is process-wide: the tests of this file run one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Dictionaries of any size are read, as those of 65,536 terms are.
fn as_if_large() -> SubstringScansGuard {
    substring_scans_on_this_thread(0, 3)
}

/// The first filter builds the index.
fn index_first() -> SubstringScansGuard {
    substring_scans_on_this_thread(usize::MAX, 0)
}

const ITEMS: usize = 5000;

/// `ITEMS` items with a title of their own each, a word they share with the
/// others of their residue, a code, a maker and a next item; 50 makers with a
/// name.
fn data() -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for i in 0..ITEMS {
        writeln!(
            t,
            ":i{i} :title \"title {i:04}\" ; :word \"word{:03}\" ; :code \"0{i}.50\"^^\
             <http://www.w3.org/2001/XMLSchema#decimal> ; :maker :m{} ; :next :i{} .",
            i % 400,
            i % 50,
            (i * 7 + 1) % ITEMS
        )
        .unwrap();
    }
    for m in 0..50 {
        writeln!(t, ":m{m} :name \"maker {m}\" .").unwrap();
    }
    t
}

fn open(data: &str) -> Database {
    let mut db = Database::build_from_str("work", data).unwrap();
    db.set_query_cache_size(0);
    db
}

fn select(where_: &str) -> String {
    format!("PREFIX : <http://ex/> SELECT * WHERE {{ {where_} }}")
}

/// Items with a title that contains `text`: more triples than a filter is
/// left alone with.
fn titled(text: &str) -> String {
    select(&format!(
        "?i :title ?t ; :maker ?m FILTER(CONTAINS(?t, \"{text}\"))"
    ))
}

fn read(db: &Database, q: &str) -> QueryResult {
    db.query_read(q, None, None).unwrap()
}

fn rows(r: &QueryResult) -> usize {
    match r {
        QueryResult::Select(rs) => rs.row_count(),
        other => panic!("not a SELECT result: {other:?}"),
    }
}

/// The scans and full index builds `f` makes on this thread.
fn work<T>(f: impl FnOnce() -> T) -> (T, u64, u64) {
    let (scans, builds) = (substring_scans(), string_index_builds());
    let r = f();
    (r, substring_scans() - scans, string_index_builds() - builds)
}

/// The rows of `q` by an evaluator of its own, and what it did.
fn evaluate(db: &Database, q: &str) -> (QueryResult, EvalStats) {
    let ev = Evaluator::new(db.dict(), db.store());
    let r = ev.evaluate(&parse(q).unwrap()).unwrap();
    (r, ev.stats())
}

/// Three constants, three scans, no index; the same ones again are known;
/// the fourth builds the index, which serves every later one. The rows are
/// those of a database whose first filter built it.
#[test]
fn the_first_three_constants_are_scanned_for_and_the_fourth_gets_an_index() {
    let _serial = serial();
    let _large = as_if_large();
    let (db, reference) = (open(&data()), open(&data()));
    let texts = ["title 12", "e 345", "le 07", "tle 4", "title 0", "99"];
    for (n, text) in texts.iter().enumerate() {
        let q = titled(text);
        let (r, scans, builds) = work(|| read(&db, &q));
        let (scan, build) = match n {
            0..=2 => (1, 0),
            3 => (0, 1),
            _ => (0, 0),
        };
        assert_eq!((scans, builds), (scan, build), "{text}");
        let full = u64::from(n >= 3);
        assert_eq!(db.string_index_builds(), (full, 0), "{text}");
        assert_eq!(db.cached_string_index().is_some(), n >= 3);
        assert!(rows(&r) > 0);
        let _first = index_first();
        assert!(read(&reference, &q) == r, "{text}");
        drop(_first);
        let _large = as_if_large();
        for text in &texts[..=n] {
            let (_, scans, builds) = work(|| read(&db, &titled(text)));
            assert_eq!((scans, builds), (0, 0), "{text} again");
        }
    }
    assert_eq!(reference.string_index_builds(), (1, 0));
}

/// Two constants of one variable are one question; `REGEX` and `STRSTARTS`
/// ask the same as `CONTAINS`.
#[test]
fn a_question_is_a_set_of_trigrams() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    let ask = |filter: &str| {
        let q = select(&format!("?i :title ?t ; :maker ?m FILTER({filter})"));
        work(|| read(&db, &q)).1
    };
    assert_eq!(ask("CONTAINS(?t, \"title\") && CONTAINS(?t, \"123\")"), 1);
    assert_eq!(ask("CONTAINS(?t, \"123\") && REGEX(?t, \"title\")"), 0);
    assert_eq!(ask("STRSTARTS(?t, \"title\") && STRENDS(?t, \"123\")"), 0);
    // Of the literals only, or of the IRIs too.
    assert_eq!(
        ask("CONTAINS(STR(?t), \"title\") && CONTAINS(?t, \"123\")"),
        0
    );
    assert_eq!(
        ask("CONTAINS(STR(?t), \"title\") && CONTAINS(STR(?t), \"123\")"),
        1
    );
    assert_eq!(db.string_index_builds(), (0, 0));
}

/// The values of a small predicate, the objects of one subject and those of a
/// handful of candidates are tested one by one: nothing else is read, and
/// nothing is built. So are the members of a small candidate set the plan
/// reads. Without a solution there is nothing to test.
#[test]
fn few_values_are_tested_without_a_list() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    for (q, found) in [
        ("?m :name ?n FILTER(CONTAINS(?n, \"maker 4\"))", 11),
        (
            "?i :maker ?m . ?m :name ?n FILTER(CONTAINS(?n, \"maker 49\"))",
            100,
        ),
        (":i7 ?p ?t FILTER(CONTAINS(STR(?t), \"title 0007\"))", 1),
        (":i7 :code ?c FILTER(CONTAINS(STR(?c), \"7.5\"))", 1),
        (
            ":i7 :word ?w . ?i :word ?w FILTER(CONTAINS(?w, \"word007\"))",
            13,
        ),
        (
            ":i7 :next ?i . ?i :title ?t FILTER(CONTAINS(?t, \"title 0050\"))",
            1,
        ),
        (
            "?m :name \"maker 7\" . ?i :maker ?m FILTER(STRSTARTS(STR(?i), \"http://ex/i70\"))",
            1,
        ),
        (
            "?i :maker :i7 ; :title ?t FILTER(CONTAINS(?t, \"title 0050\"))",
            0,
        ),
    ] {
        let q = select(q);
        for _ in 0..2 {
            let (r, scans, builds) = work(|| read(&db, &q));
            assert_eq!((rows(&r), scans, builds), (found, 0, 0), "{q}");
        }
        let (_, stats) = evaluate(&db, &q);
        assert_eq!(stats.substring_scans, 0, "{q}");
        assert!(stats.substring_members <= 60, "{q}: {stats:?}");
    }
    assert_eq!(db.string_index_builds(), (0, 0));
    assert!(db.cached_string_index().is_none());
}

/// An EXISTS prepared for each of a thousand rows, with four thousand values
/// each to test: the values are tested one by one only as long as that costs
/// less than one scan, which serves the rest.
#[test]
fn a_filter_asked_once_per_row_turns_to_one_scan() {
    let _serial = serial();
    let _large = as_if_large();
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for i in 0..1000 {
        writeln!(t, ":a{i} :of :b{} .", i % 7).unwrap();
    }
    for v in 0..4000 {
        for b in 0..7 {
            writeln!(t, ":b{b} :value \"value {v}\" .").unwrap();
        }
    }
    for v in 0..20_000 {
        writeln!(t, ":x :other \"other {v}\" .").unwrap();
    }
    let db = open(&t);
    let q = select(
        "?a :of ?b FILTER EXISTS { ?b :value ?v ; :value ?w \
         FILTER(CONTAINS(STR(?v), \"lue 399\") && STRENDS(STR(?w), \"3998\")) }",
    );
    let (r, stats) = evaluate(&db, &q);
    assert_eq!(rows(&r), 1000);
    assert!((1..=2).contains(&stats.substring_scans), "{stats:?}");
    let live = (db.dict().entity_num() + db.dict().literal_num()) as u64;
    assert!(
        stats.substring_members > 0 && stats.substring_members <= live / 3,
        "{stats:?}, {live} terms"
    );
    let _first = index_first();
    assert!(read(&db, &q) == r);
}

/// The list found for a variable the plan reads holds every term. It serves
/// where the literals would do: for the same patterns once their plan is known,
/// and for another query with the variable in one pattern.
#[test]
fn a_list_of_all_terms_answers_for_the_literals() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    let twice = "?i :title ?t . ?j :title ?t FILTER(CONTAINS(?t, \"title 1\"))";
    let q = select(&format!("{{ {twice} }} UNION {{ {twice} }}"));
    let (r, scans, builds) = work(|| read(&db, &q));
    assert_eq!((rows(&r), scans, builds), (2000, 1, 0));
    let (r, scans, builds) = work(|| read(&db, &titled("title 1")));
    assert_eq!((rows(&r), scans, builds), (1000, 0, 0));
}

/// The values of a small predicate are tested on every run, but not for ever:
/// when that has cost as much as a list, the next question gets one, which
/// serves it from there on; and an index follows if the constants differ.
#[test]
fn small_questions_without_end_get_a_list() {
    let _serial = serial();
    let _large = as_if_large();
    let mut t = data();
    for n in 0..1000 {
        writeln!(t, ":n{n} :motto \"motto {n:03}\" .").unwrap();
    }
    let db = open(&t);
    let ask = |text: &str| {
        let q = select(&format!("?n :motto ?t FILTER(CONTAINS(?t, \"{text}\"))"));
        let (r, scans, builds) = work(|| read(&db, &q));
        assert!(rows(&r) > 0, "{text}");
        (scans, builds)
    };
    let tested = (db.dict().entity_num() + db.dict().literal_num()) / 3 / 1000;
    assert!(tested >= 4);
    for n in 0..tested {
        assert_eq!(ask("motto 7"), (0, 0), "run {n}");
    }
    assert_eq!(ask("motto 7"), (1, 0));
    for n in 0..3 * tested {
        assert_eq!(ask("motto 7"), (0, 0), "run {n} with a list");
    }
    let mut work = (0, 0);
    for n in 0..3 * (tested + 1) {
        let (scans, builds) = ask(&format!("motto {n:03}"));
        work = (work.0 + scans, work.1 + builds);
    }
    assert_eq!(work, (2, 1));
    assert_eq!(db.string_index_builds(), (1, 0));
}

/// The constant of a filter below EXISTS comes from each outer row: the
/// index is built after three of them, once — also where nothing is kept
/// beyond the query.
#[test]
fn many_constants_of_one_query_build_one_index() {
    let _serial = serial();
    let _large = as_if_large();
    let mut t = data();
    for n in 0..40 {
        writeln!(t, "<http://ex/n{n}> <http://ex/needle> \"title {n:02}\" .").unwrap();
    }
    let db = open(&t);
    let q =
        select("?n :needle ?x FILTER EXISTS { ?i :title ?t ; :maker ?m FILTER(CONTAINS(?t, ?x)) }");
    let (r, scans, builds) = work(|| read(&db, &q));
    assert_eq!((rows(&r), scans, builds), (40, 3, 1));
    let ((r, stats), scans, builds) = work(|| evaluate(&db, &q));
    assert_eq!((rows(&r), scans, builds), (40, 3, 1));
    assert_eq!(stats.substring_scans, 3);
}

/// Four readers with one constant scan at the same time (none waits for
/// another), and count as one question.
#[test]
fn readers_with_one_constant_ask_one_question() {
    let _serial = serial();
    let db = open(&data());
    // Each reader's scan waits at its first check until all four are there.
    let (arrived, all) = (Mutex::new(0), Condvar::new());
    let meeting = Arc::new((arrived, all));
    let there = Arc::clone(&meeting);
    build_hook::set(Some(Arc::new(move |_: Option<&AtomicBool>| {
        thread_local!(static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        if HERE.with(|h| h.replace(true)) {
            return;
        }
        let (arrived, all) = &*there;
        let mut n = arrived.lock().unwrap();
        *n += 1;
        all.notify_all();
        while *n < 4 {
            let (next, timeout) = all.wait_timeout(n, HANG_GUARD).unwrap();
            n = next;
            assert!(
                !timeout.timed_out(),
                "a reader waits for another (hang guard)"
            );
        }
    })));
    struct Unhook;
    impl Drop for Unhook {
        fn drop(&mut self) {
            build_hook::set(None);
        }
    }
    let unhook = Unhook;
    let answers: Vec<(QueryResult, u64)> = thread::scope(|s| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let _large = as_if_large();
                    let (r, scans, _) = work(|| read(&db, &titled("title 1")));
                    (r, scans)
                })
            })
            .collect();
        readers.into_iter().map(|r| r.join().unwrap()).collect()
    });
    drop(unhook);
    for (r, scans) in &answers {
        assert!(*r == answers[0].0);
        assert_eq!(*scans, 1);
    }
    assert_eq!(db.string_index_builds(), (0, 0));
    // One question: two more are scanned for before the index is built.
    let _large = as_if_large();
    for (text, want) in [
        ("title 1", (0, 0)),
        ("title 2", (1, 0)),
        ("title 3", (1, 0)),
        ("title 4", (0, 1)),
    ] {
        let (_, scans, builds) = work(|| read(&db, &titled(text)));
        assert_eq!((scans, builds), want, "{text}");
    }
}

/// While one reader builds the index, another's new question is answered by
/// a scan: it does not wait, and its rows come in the same order.
#[test]
fn a_reader_scans_while_another_builds() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    for text in ["title 1", "title 2", "title 3"] {
        read(&db, &titled(text));
    }
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let held = Arc::clone(&gate);
    let first = AtomicUsize::new(0);
    build_hook::set(Some(Arc::new(move |_: Option<&AtomicBool>| {
        if first.fetch_add(1, Ordering::SeqCst) == 0 {
            let (state, changed) = &*held;
            let mut s = state.lock().unwrap();
            s.0 = true;
            changed.notify_all();
            while !s.1 {
                let (next, timeout) = changed.wait_timeout(s, HANG_GUARD).unwrap();
                s = next;
                if timeout.timed_out() {
                    return;
                }
            }
        }
    })));
    thread::scope(|s| {
        let builder = s.spawn(|| {
            let _large = as_if_large();
            work(|| read(&db, &titled("title 4")))
        });
        let (state, changed) = &*gate;
        let mut s = state.lock().unwrap();
        while !s.0 {
            let (next, timeout) = changed.wait_timeout(s, HANG_GUARD).unwrap();
            s = next;
            assert!(!timeout.timed_out(), "no build started (hang guard)");
        }
        drop(s);
        let (scanned, scans, builds) = work(|| read(&db, &titled("title 4")));
        state.lock().unwrap().1 = true;
        changed.notify_all();
        let (built, built_scans, built_builds) = builder.join().unwrap();
        build_hook::set(None);
        assert_eq!((scans, builds), (1, 0));
        assert_eq!((built_scans, built_builds), (0, 1));
        assert!(scanned == built);
    });
    assert_eq!(db.string_index_builds(), (1, 0));
}

/// A scan stops at the check that sees the flag; the query is cancelled, and
/// nothing is kept or counted.
#[test]
fn a_cancelled_scan_keeps_nothing() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    let flag = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&checks);
    // Raised by the scan's third check: in the middle of the dictionary.
    build_hook::set(Some(Arc::new(move |cancel: Option<&AtomicBool>| {
        if counted.fetch_add(1, Ordering::SeqCst) == 2 {
            cancel
                .expect("a cancellable scan")
                .store(true, Ordering::SeqCst);
        }
    })));
    let r = db.query_read(&titled("title 1"), Some(Arc::clone(&flag)), None);
    build_hook::set(None);
    assert!(matches!(r, Err(GStoreError::Cancelled)), "{r:?}");
    assert_eq!(
        checks.load(Ordering::SeqCst),
        3,
        "checks after the flag was seen"
    );
    for text in ["title 1", "title 2", "title 3"] {
        let (_, scans, builds) = work(|| read(&db, &titled(text)));
        assert_eq!((scans, builds), (1, 0), "{text}");
    }
}

/// A write that adds or frees terms makes what was found worthless, one that
/// does not leaves it; an index that is there is extended, not replaced by
/// scans. The answers follow the data.
#[test]
fn what_is_kept_follows_the_dictionary() {
    let _serial = serial();
    let _large = as_if_large();
    let mut db = open(&data());
    let q = titled("title 49");
    let found = |db: &Database| {
        let (r, scans, builds) = work(|| read(db, &q));
        (rows(&r), scans, builds)
    };
    assert_eq!(found(&db), (100, 1, 0));
    let write = |db: &mut Database, u: &str| {
        db.query(&format!("PREFIX : <http://ex/> {u}")).unwrap();
    };
    // No new term.
    write(&mut db, "INSERT DATA { :i1 :title \"title 4900\" }");
    assert_eq!(found(&db), (101, 0, 0));
    // A new one, twice; one freed, whose id is used again.
    write(&mut db, "INSERT DATA { :i1 :title \"new title 49\" }");
    assert_eq!(found(&db), (102, 1, 0));
    write(&mut db, "DELETE DATA { :i1 :title \"new title 49\" }");
    assert_eq!(found(&db), (101, 1, 0));
    write(
        &mut db,
        "INSERT DATA { :i1 :title \"another\" , \"title 49 again\" }",
    );
    assert_eq!(found(&db), (102, 1, 0));
    // Each state had one question so far; the last one gets three more.
    for text in ["title 1", "title 2", "title 3"] {
        read(&db, &titled(text));
    }
    assert_eq!(db.string_index_builds(), (1, 0));
    // The index, once there, is brought up to date.
    write(&mut db, "INSERT DATA { :i1 :title \"title 49 at last\" }");
    assert_eq!(found(&db), (103, 0, 0));
    assert_eq!(db.string_index_builds(), (1, 1));
}

/// Who asks one question after each write never gets an index, whose upkeep
/// would cost a scan each time; who asks two gets it after a few writes.
#[test]
fn questions_between_writes_add_up_to_an_index() {
    let _serial = serial();
    let _large = as_if_large();
    let insert = |db: &mut Database, n: usize| {
        let u = format!("INSERT DATA {{ <http://ex/n{n}> <http://ex/title> \"title 1 new {n}\" }}");
        db.query(&u).unwrap();
    };
    let mut db = open(&data());
    for n in 0..8 {
        insert(&mut db, n);
        let (_, scans, _) = work(|| read(&db, &titled("title 1")));
        assert_eq!(scans, 1, "write {n}");
    }
    assert_eq!(db.string_index_builds(), (0, 0));
    let mut db = open(&data());
    let (_, scans, builds) = work(|| {
        for n in 0..8 {
            insert(&mut db, n);
            read(&db, &titled("title 1"));
            read(&db, &titled("title 2"));
        }
    });
    // Three writes with a scan more than an index would take each.
    assert_eq!((scans, builds), (5, 1));
    assert_eq!(db.string_index_builds(), (1, 5));
}

/// The WHERE clause of an update asks and leaves lists like a query, also in
/// a transaction; a rollback that gives back the dictionary's ids does not
/// bring back what was found before it.
#[test]
fn updates_and_transactions_share_what_is_kept() {
    let _serial = serial();
    let _large = as_if_large();
    let mut db = open(&data());
    let q = titled("title 49");
    let u = "PREFIX : <http://ex/> INSERT { ?i :maker :m1 } WHERE { \
             ?i :title ?t ; :maker ?m FILTER(CONTAINS(?t, \"title 49\")) }";
    let (_, scans, builds) = work(|| db.query(u).unwrap());
    assert_eq!((scans, builds), (1, 0));
    let (r, scans, _) = work(|| read(&db, &q));
    assert_eq!(scans, 0, "the update's list is kept: it added no term");
    db.begin().unwrap();
    db.query("PREFIX : <http://ex/> INSERT DATA { :i1 :title \"title 49 in here\" }")
        .unwrap();
    let (inside, scans, _) = work(|| read(&db, &q));
    assert_eq!(scans, 1);
    assert_eq!(rows(&inside), rows(&r) + 1);
    db.rollback().unwrap();
    assert!(read(&db, &q) == r);
    assert_eq!(db.string_index_builds(), (0, 0));
}

/// The base state of a `ConcurrentDb` starts with the lists its database
/// found, and keeps the index the fourth question of its own gets, for every
/// view of it; a view of another state keeps to itself.
#[test]
fn a_snapshot_starts_with_what_its_database_found() {
    let _serial = serial();
    let _large = as_if_large();
    let db = open(&data());
    for text in ["title 1", "title 2"] {
        read(&db, &titled(text));
    }
    let c = ConcurrentDb::new(db);
    let ask = |view: &gstore::concurrent::VersionView<'_>, text: &str| {
        let (_, scans, builds) = work(|| view.query(&titled(text)).unwrap());
        (scans, builds)
    };
    let base = c.version_view();
    assert_eq!(ask(&base, "title 2"), (0, 0));
    assert_eq!(ask(&base, "title 3"), (1, 0));
    c.run_txn(4, |t| {
        t.insert(Triple::new(
            Term::iri("http://ex/i1"),
            Term::iri("http://ex/title"),
            Term::plain_literal("title of a later state"),
        ));
        Ok(())
    })
    .unwrap();
    // The later state's dictionary is another one: found out per query.
    let later = c.version_view();
    for _ in 0..2 {
        assert_eq!(ask(&later, "title 1"), (1, 0));
    }
    for (n, text) in [
        "title 4", "title 5", "title 6", "title 7", "title 8", "title 9",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            ask(&c.version_view_at(0), text),
            (u64::from(n < 2), u64::from(n == 2)),
            "{text}"
        );
    }
}
