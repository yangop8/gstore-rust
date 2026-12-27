//! Data test: `ORDER BY ?v … LIMIT` evaluated from the best values of `?v` on
//! (`src/query/best_first.rs`), in the order the store keeps them in
//! (`src/store/value_order.rs`).
//!
//! Whatever the values, the filters around them, and whether an attempt
//! answers the query or is given up half-way, the rows must be those of the
//! full evaluation, in its order. The randomized test compares the two; the
//! others show with the evaluator's counters ([`EvalStats`]) when there is an
//! attempt, what it reads, and what it may cost.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{best_first_on_this_thread, BestFirst, EvalStats, TopKOptions};
use gstore::query::{Evaluator, QueryResult};
use gstore::store::{IdVisitor, KeptOrder, TripleSource, TripleStore};
use gstore::GStoreError;

const EX: &str = "http://ex/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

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
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'x, T: ?Sized>(&mut self, xs: &'x [&'x T]) -> &'x T {
        xs[self.below(xs.len())]
    }
}

fn iri(local: &str) -> Term {
    Term::iri(format!("{EX}{local}"))
}

fn typed(text: &str, datatype: &str) -> Term {
    Term::typed_literal(text, format!("{XSD}{datatype}"))
}

fn int(i: i64) -> Term {
    typed(&i.to_string(), "integer")
}

type T3 = (Term, Term, Term);

/// A default graph and named graphs over one dictionary.
struct Data {
    dict: Dictionary,
    store: TripleStore,
    named: BTreeMap<u32, TripleStore>,
}

impl Data {
    fn new(default: &[T3], named: &[(Term, Vec<T3>)]) -> Data {
        let mut dict = Dictionary::new();
        let store = |dict: &mut Dictionary, triples: &[T3]| {
            let ids = triples.iter().map(|(s, p, o)| {
                let pred = dict.intern_predicate(&p.dict_key());
                IdTriple::new(dict.intern_term(s), pred, dict.intern_term(o))
            });
            let ids: Vec<IdTriple> = ids.collect();
            let mut store = TripleStore::new();
            store.bulk_load(ids);
            store
        };
        let default = store(&mut dict, default);
        let mut graphs = BTreeMap::new();
        for (name, triples) in named {
            let graph = store(&mut dict, triples);
            graphs.insert(dict.intern_term(name), graph);
        }
        Data {
            dict,
            store: default,
            named: graphs,
        }
    }

    /// The rows of `q`, evaluated under `mode`, and the work done.
    fn run(&self, q: &str, mode: BestFirst) -> (QueryResult, EvalStats) {
        self.run_with(q, mode, TopKOptions::ALL)
    }

    fn run_with(&self, q: &str, mode: BestFirst, opts: TopKOptions) -> (QueryResult, EvalStats) {
        let _mode = best_first_on_this_thread(mode);
        let q = format!("{PREFIX}{q}");
        let query = parse(&q).unwrap_or_else(|e| panic!("{e} in {q}"));
        let ev = Evaluator::new(&self.dict, &self.store)
            .with_named(&self.named)
            .with_topk_options(opts);
        let rows = ev.evaluate(&query).unwrap_or_else(|e| panic!("{e} in {q}"));
        (rows, ev.stats())
    }

    /// The rows of the full evaluation.
    fn full(&self, q: &str) -> QueryResult {
        self.run_with(q, BestFirst::Off, TopKOptions::NONE).0
    }
}

// ---- random data and queries ---------------------------------------------

/// A literal or another term, many of which tie with others or compare with
/// them in unusual ways.
fn any_value(rng: &mut Rng) -> Term {
    let n = rng.below(24) as i64 - 6;
    match rng.below(24) {
        0 => typed(&format!("0{}", n.abs()), "integer"),
        1 => typed(&format!("{n}.0"), "decimal"),
        2 => typed(&format!("{n}.{}", rng.below(10)), "decimal"),
        3 => typed(&format!("{n}e0"), "double"),
        4 => typed(&format!("{n}.1"), "float"),
        5 => typed(rng.pick(&["NaN", "INF", "-INF", "-0", "0"]), "double"),
        6 => typed(
            rng.pick(&["NaN", "0.1", "16777216", "INF", "1e-44"]),
            "float",
        ),
        7 => {
            let beyond_floats = "9".repeat(40);
            let large = ["9007199254740993", "9007199254740992", "16777217"];
            let large = [large[0], large[1], large[2], &beyond_floats];
            typed(rng.pick(&large), "integer")
        }
        8 => typed(rng.pick(&["true", "false"]), "boolean"),
        9 => typed(
            rng.pick(&[
                "2020-01-01T00:00:00Z",
                "2020-01-01T01:00:00+01:00",
                "1999-12-31T00:00:00Z",
                "2020-01-02T00:00:00Z",
            ]),
            "dateTime",
        ),
        10 => Term::Literal {
            value: text(rng),
            datatype: None,
            lang: Some(rng.pick(&["en", "de"]).into()),
        },
        11 => typed(&text(rng), "string"),
        12 => typed(&text(rng), "token"),
        13..=15 => Term::plain_literal(text(rng)),
        16 => iri(&format!("v{}", rng.below(6))),
        17 => Term::blank(format!("b{}", rng.below(6))),
        _ => int(n),
    }
}

/// Texts that begin alike for a while, or end early.
fn text(rng: &mut Rng) -> String {
    let head = rng.pick(&[
        "",
        "a",
        "the same beginning ",
        "the same beginning of ",
        "z\u{e9}",
    ]);
    format!(
        "{head}{}",
        rng.pick(&["", "\0", "1", "10", "2", "b", "long enough to matter"])
    )
}

fn random_triples(rng: &mut Rng, n: usize) -> Vec<T3> {
    let numbers = rng.chance(40);
    let few = rng.chance(30);
    let mut out = Vec::new();
    for i in 0..n {
        let x = || iri(&format!("x{i}"));
        for _ in 0..rng.below(4).clamp(1, 2) {
            let v = match (numbers, few) {
                (true, true) => int(rng.below(3) as i64),
                (true, false) => int(rng.below(n) as i64),
                (false, true) => typed(rng.pick(&["1", "01", "2"]), "integer"),
                (false, false) => any_value(rng),
            };
            out.push((x(), iri("val"), v));
        }
        for _ in 0..rng.below(4) {
            out.push((x(), iri("link"), iri(&format!("x{}", rng.below(n)))));
        }
        if rng.chance(80) {
            out.push((
                x(),
                iri("name"),
                Term::plain_literal(format!("n{}", rng.below(9))),
            ));
        }
        for kind in ["type", "kind"] {
            if rng.chance(30) {
                out.push((x(), iri(kind), iri("T")));
            }
        }
        if rng.chance(20) {
            let v = any_value(rng);
            out.push((x(), iri("other"), v));
        }
    }
    out
}

/// A constant as SPARQL writes it.
fn constant(rng: &mut Rng) -> String {
    match any_value(rng) {
        Term::Blank(_) => "5".into(),
        t => t.to_ntriples(),
    }
}

/// A conjunct of a FILTER that tests `?v`.
fn value_test(rng: &mut Rng) -> String {
    let op = rng.pick(&["<", "<=", ">", ">=", "=", "!="]);
    let c = constant(rng);
    match rng.below(12) {
        10 => format!("{} {op} ?v + {}", rng.below(20), rng.below(9)),
        11 => {
            let of = rng.pick(&["STRLEN(?v)", "-?v", "ABS(?v)", "STR(?v)", "?v * 2"]);
            format!("{c} {op} {of}")
        }
        0..=4 => format!("?v {op} {c}"),
        5 => format!("{c} {op} ?v"),
        6 => format!("?v > {c} && ?v <= {}", constant(rng)),
        7 => format!("?v IN ({c}, {}, 3)", constant(rng)),
        8 => format!("(?v {op} {c} || ?v = 2)"),
        _ => "CONTAINS(STR(?v), \"1\")".into(),
    }
}

/// `ORDER BY ?v … LIMIT` over a star around `?x` with everything that may be
/// around it, and some shapes that must not be evaluated from the best values.
fn random_query(rng: &mut Rng) -> String {
    let mut patterns = vec!["?x :val ?v".to_string()];
    for (p, percent) in [
        ("?x :name ?n", 50),
        ("?x :link ?l", 40),
        ("?x :type :T", 30),
        ("?l :name ?m", 25),
        ("?x :other ?v", 5),
        ("?w ?q ?x", 5),
        ("?x ?p ?o", 8),
        ("?x ?q :T", 12),
        ("?l :val ?v", 5),
    ] {
        if rng.chance(percent) {
            patterns.insert(rng.below(patterns.len() + 1), p.to_string());
        }
    }
    let mut body = patterns.join(" . ");
    if rng.chance(40) {
        body = format!("{body} FILTER({})", value_test(rng));
    }
    if rng.chance(25) {
        let other = rng.pick(&[
            "?n > \"n3\"",
            "STR(?v) != ?n",
            "?x != :x3",
            "?l = ?x",
            "?v != ?l",
        ]);
        body = format!("{body} FILTER({other})");
    }
    if rng.chance(20) {
        let bind = rng.pick(&["STR(?v)", "?x", "?n", "1 + 1"]);
        body = format!("{body} BIND({bind} AS ?b)");
        if rng.chance(50) {
            body = format!("{body} FILTER(?b != \"1\")");
        }
    }
    match rng.below(14) {
        0 => body = format!("{{ {body} }} UNION {{ ?x :other ?v }}"),
        1 => body = format!("{body} OPTIONAL {{ ?x :link ?o2 }}"),
        2 => body = format!("{body} MINUS {{ ?x :type :T }}"),
        3 => body = format!("{body} {{ ?x :name ?n2 }}"),
        4..=6 => body = format!("GRAPH :g1 {{ {body} }}"),
        7 => body = format!("GRAPH ?g {{ {body} }}"),
        _ => {}
    }
    let key = rng.pick(&["?v", "DESC(?v)"]);
    let later = rng.pick(&["", "", " ?n", " DESC(?x)", " STR(?v) ?x"]);
    let select = rng.pick(&[
        "*",
        "*",
        "*",
        "?x ?v",
        "DISTINCT ?v",
        "(STR(?v) AS ?s) ?x ?v",
    ]);
    let most = if rng.chance(20) { 60 } else { 8 };
    let limit = 1 + rng.below(most);
    let offset = if rng.chance(25) { rng.below(10) } else { 0 };
    format!(
        "SELECT {select} WHERE {{ {body} }} ORDER BY {key}{later} LIMIT {limit} OFFSET {offset}"
    )
}

/// How many times the usual number of datasets (`GSTORE_TEST_SCALE`), and the
/// first seed (`GSTORE_TEST_SEED`): for longer runs by hand.
fn from_env(name: &str, default: u64) -> u64 {
    let set = std::env::var(name).ok();
    set.and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[test]
fn the_rows_are_those_of_the_full_evaluation() {
    let (mut answered, mut given_up, mut named) = (0, 0, 0);
    let seed = from_env("GSTORE_TEST_SEED", 11);
    for round in 0..60 * from_env("GSTORE_TEST_SCALE", 1) {
        let mut rng = Rng(seed.wrapping_add(round).wrapping_mul(0x5851_F42D_4C95_7F2D));
        let n = 1 + rng.below(70);
        let default = random_triples(&mut rng, n);
        let graphs = [1, 2].map(|g| (iri(&format!("g{g}")), random_triples(&mut rng, n / g + 1)));
        let data = Data::new(&default, &graphs);
        for _ in 0..40 {
            let q = random_query(&mut rng);
            let full = data.full(&q);
            let few = rng.below(3000) as u64;
            for mode in [BestFirst::Always, BestFirst::Within(few), BestFirst::Auto] {
                let (rows, work) = data.run(&q, mode);
                assert_eq!(rows, full, "round {round}, {mode:?}: {q}");
                answered += work.best_first_runs;
                named += u64::from(work.best_first_runs > 0 && q.contains("GRAPH"));
                given_up += u64::from(work.best_first_work > 0 && work.best_first_runs == 0);
            }
        }
    }
    // Both ends of an attempt were met often.
    assert!(answered > 1000, "{answered}");
    assert!(named > 100, "{named}");
    assert!(given_up > 100, "{given_up}");
}

// ---- when there is an attempt, and what it costs -------------------------

/// `n` items, each with a `:val` of its own (0 to `n`, in no order), a `:few`
/// of two values, a `:level` of a hundred, a `:name` that has the value in it, a
/// link to an item with an opposite value and, one in a hundred, the type
/// `:Rare`.
fn items(n: i64) -> Data {
    let mut t = Vec::new();
    // (A permutation, `n` being no multiple of 7919.)
    let val = |i: i64| (i * 7919 + 5) % n;
    let mut by_val = vec![0; n as usize];
    for i in 0..n {
        by_val[val(i) as usize] = i;
    }
    let item = |i: i64| iri(&format!("x{i}"));
    for i in 0..n {
        t.push((item(i), iri("val"), int(val(i))));
        t.push((item(i), iri("few"), int(i % 2)));
        t.push((item(i), iri("level"), int(i % 100)));
        t.push((
            item(i),
            iri("name"),
            Term::plain_literal(format!("n{}", val(i))),
        ));
        t.push((
            item(i),
            iri("link"),
            item(by_val[(n - 1 - val(i)) as usize]),
        ));
        if i % 100 == 0 {
            t.push((item(i), iri("type"), iri("Rare")));
        }
    }
    let graph = t.clone();
    Data::new(&t, &[(iri("g"), graph)])
}

impl Data {
    /// Ask `q` until the store has made the order it can use; how many asked
    /// before.
    fn warm(&self, q: &str) -> usize {
        for asked in 0..100 {
            let (_, work) = self.run(q, BestFirst::Auto);
            assert!(work.best_first_runs <= work.value_orders_made, "{q}");
            if work.value_orders_made == 1 {
                return asked;
            }
        }
        panic!("no order made: {q}");
    }

    /// `q` with an attempt allowed, checked against the full evaluation, and
    /// the work of the same evaluation without the attempt.
    fn both(&self, q: &str) -> (EvalStats, EvalStats) {
        let (rows, work) = self.run(q, BestFirst::Auto);
        let (without, all) = self.run(q, BestFirst::Off);
        assert_eq!(rows, without, "{q}");
        assert_eq!(rows, self.full(q), "{q}");
        assert_eq!((all.best_first_runs, all.best_first_work), (0, 0), "{q}");
        (work, all)
    }
}

/// The first query never makes the order, one of the next few does, and the
/// others after it use it: they look at the best values and nothing else.
#[test]
fn the_best_values_are_enough_once_they_are_in_order() {
    let data = items(20_000);
    let top = "SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY DESC(?v) LIMIT 10";
    let asked = data.warm(top);
    assert!((1..=4).contains(&asked), "{asked}");
    for q in [
        top.to_string(),
        top.replace("DESC(?v)", "?v"),
        top.replace("DESC(?v)", "?v DESC(?n)"),
        top.replace("DESC(?v)", "?v STR(?x)"),
        // With a condition on another variable, and an expression.
        top.replace("?n }", "?n FILTER(!STRENDS(?n, \"3\")) }"),
        top.replace("?n }", "?n BIND(STR(?v) AS ?b) }"),
    ] {
        let (work, all) = data.both(&q);
        assert_eq!(
            (work.best_first_runs, work.value_orders_made),
            (1, 0),
            "{q}"
        );
        assert!(work.best_first_subjects <= 200, "{q}: {work:?}");
        assert!(work.scanned <= 1000, "{q}: {work:?}");
        assert!(all.scanned >= 20_000, "{q}: {all:?}");
    }
    // Each graph has its own order.
    let named = "SELECT * WHERE { GRAPH :g { ?x :val ?v ; :name ?n } } ORDER BY DESC(?v) LIMIT 10";
    assert_eq!(data.warm(named), asked);
    assert_eq!(data.both(named).0.best_first_runs, 1);
}

/// Sets of values that cut the first scan leave the rows whose look-ups the
/// best values spare: those are what an attempt is held against, not how few
/// values or rows are left. (Ten values of a hundred have 2,000 rows here.)
#[test]
fn sets_of_other_values_leave_the_best_ones_their_turn() {
    let data = items(20_000);
    data.warm("SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY DESC(?v) LIMIT 10");
    let top = "SELECT * WHERE { ?x :level ?l ; :val ?v FILTER(?l < 10) } ORDER BY DESC(?v) LIMIT 5";
    let (work, all) = data.both(top);
    assert_eq!((work.value_sets, all.value_sets), (1, 1), "{work:?}");
    assert_eq!(work.best_first_runs, 1, "{work:?}");
    // (An eighth of a row and a look-up for each.)
    assert!(work.best_first_work <= 2000 * 72 / 8, "{work:?}");
    assert!(all.scanned - work.scanned >= 3800, "{work:?} {all:?}");
    // No attempt for more solutions than that pays for, nor where the rows may
    // be dropped before the look-up: by the bound of the heap, or by a condition
    // on more than one variable.
    for q in [
        top.replace("LIMIT 5", "LIMIT 10"),
        top.replace("DESC(?v)", "DESC(?l)"),
        top.replace("?l < 10", "?l < 10 && STRLEN(STR(?x)) > ?l"),
    ] {
        let (work, _) = data.both(&q);
        assert_eq!((work.value_sets, work.best_first_work), (1, 0), "{q}");
    }
}

/// No set of a good share of the rows is made first, though it costs a reader of
/// all rows less than what it spares: the best values may well spare nearly all.
#[test]
fn a_set_that_spares_a_part_is_not_made_before_the_best_values() {
    let data = items(20_000);
    data.warm("SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY DESC(?v) LIMIT 10");
    for below in [20, 25, 30] {
        let top = format!(
            "SELECT * WHERE {{ ?x :val ?v ; :level ?l FILTER(?l < {below}) }} \
             ORDER BY DESC(?v) LIMIT 5"
        );
        let (work, all) = data.both(&top);
        assert_eq!((work.value_sets, all.value_sets), (0, 1), "{top}: {work:?}");
        assert_eq!(work.best_first_runs, 1, "{top}: {work:?}");
        assert!(work.scanned <= 100, "{top}: {work:?}");
        assert!(
            work.value_set_work < all.value_set_work,
            "{top}: {work:?} {all:?}"
        );
    }
}

/// An order lasts until its values change. One that has saved its price by
/// then, the values looked at included, is made again after as few queries as
/// the first; one that has not is not. So there are few where the values
/// change before each query, and the same one all along where others do.
#[test]
fn orders_are_made_as_often_as_they_pay() {
    let top = "SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY DESC(?v) LIMIT 10";
    // 60 queries, and before every so many of them a new best value of `:val`
    // or of another predicate.
    let made = |every: usize, pred: &str| {
        let mut data = items(20_000);
        let mut made = 0;
        for asked in 0..60 {
            if asked % every == 0 {
                let pred = data.dict.intern_predicate(&iri(pred).dict_key());
                let value = data.dict.intern_term(&int(30_000 + asked as i64));
                let item = data.dict.intern_term(&iri(&format!("x{asked}")));
                data.store.insert(IdTriple::new(item, pred, value));
            }
            let (rows, work) = data.run(top, BestFirst::Auto);
            if asked % 7 == 0 {
                assert_eq!(rows, data.full(top), "{asked}");
            }
            made += work.value_orders_made;
        }
        made
    };
    assert_eq!(made(10, "val"), 6);
    assert_eq!(made(1, "other"), 1);
    assert_eq!(made(1, "val"), 3);
}

/// Pages by key begin at the key, however far down it is: no subject is
/// fetched for a value that does not pass, and only a few values are looked
/// at that do not.
#[test]
fn values_that_fail_a_test_cost_no_look_up() {
    let data = items(20_000);
    let page = |test: &str, key: &str| {
        format!("SELECT * WHERE {{ ?x :val ?v ; :name ?n FILTER({test}) }} ORDER BY {key} LIMIT 10")
    };
    data.warm(&page("?v < 9000", "DESC(?v)"));
    for (test, key) in [
        ("?v < 9000", "DESC(?v)"),
        ("?v <= 40", "DESC(?v)"),
        ("?v > 9000", "?v"),
        ("5000 <= ?v && ?v < 8000", "?v"),
        ("5000 <= ?v && ?v < 8000", "DESC(?v)"),
        ("?v < 5000.5", "DESC(?v)"),
        ("?v = 4321", "?v"),
        ("?v < 9000 && !STRENDS(?n, \"3\")", "DESC(?v)"),
        // Beside a comparison, or without one, the values are tested in turn.
        ("?v < 9000 && !STRENDS(STR(?v), \"3\")", "DESC(?v)"),
    ] {
        let q = page(test, key);
        let (work, _) = data.both(&q);
        assert_eq!(work.best_first_runs, 1, "{q}");
        // (Where one row in ten is dropped, the first ten subjects give nine,
        // and not many more are read for the tenth.)
        assert!(work.best_first_subjects <= 20, "{q}: {work:?}");
    }
    // Fewer pass than are asked for: when no value is left, these are all.
    let few = page("5000 <= ?v && ?v < 5010", "?v").replace("LIMIT 10", "LIMIT 20");
    let (work, _) = data.both(&few);
    assert_eq!((work.best_first_runs, work.best_first_subjects), (1, 10));
    // None passes.
    let (work, _) = data.both(&page("?v < -5", "?v"));
    assert_eq!((work.best_first_runs, work.best_first_subjects), (1, 0));
    let (work, _) = data.both(&page("?v < \"n\"", "?v"));
    assert_eq!((work.best_first_runs, work.best_first_subjects), (1, 0));
}

/// A constant is a bound for `?v` only where `?v` itself is compared with it, on
/// whichever side it stands.
#[test]
fn a_constant_compared_with_an_expression_is_no_bound() {
    let data = items(20_000);
    let q = |test: &str, key: &str| {
        format!("SELECT * WHERE {{ ?x :val ?v FILTER({test}) }} ORDER BY {key} LIMIT 3")
    };
    data.warm(&q("?v < 9000", "DESC(?v)"));
    for (test, key, first) in [
        ("9000 < ?v", "?v", 9001),
        ("9000 < ?v + 1000", "?v", 8001),
        ("9000 > ?v + 1000", "DESC(?v)", 7999),
        ("9000 >= ?v * 2", "DESC(?v)", 4500),
        ("-9000 <= -?v", "DESC(?v)", 9000),
        ("3 = STRLEN(STR(?v))", "?v", 100),
    ] {
        let q = q(test, key);
        let (work, _) = data.both(&q);
        assert!(work.best_first_work > 0, "{q}");
        let QueryResult::Select(rows) = data.run(&q, BestFirst::Always).0 else {
            panic!("{q}");
        };
        let at = rows.vars.iter().position(|v| v == "v").unwrap();
        let best = rows.rows[0][at].clone();
        assert_eq!(best, Some(int(first).to_ntriples()), "{q}");
    }
}

/// What an attempt may cost that finds nothing: an eighth of the first scan
/// of the full evaluation, which then does what it does without it.
#[test]
fn an_attempt_that_fails_costs_little_and_leaves_nothing_behind() {
    let data = items(20_000);
    for few in ["few", "val"] {
        data.warm(&format!(
            "SELECT * WHERE {{ ?x :{few} ?v }} ORDER BY DESC(?v) LIMIT 10"
        ));
    }
    for (q, tried) in [
        // The best values belong to the items the filter rejects.
        (
            "SELECT * WHERE { ?x :val ?v ; :name ?n FILTER(STRLEN(?n) < 5) } \
             ORDER BY DESC(?v) LIMIT 10",
            true,
        ),
        (
            "SELECT * WHERE { ?x :val ?v ; :name ?n FILTER(?v < 9000 && STRLEN(?n) < 5) } \
             ORDER BY DESC(?v) LIMIT 10",
            true,
        ),
        // Two values, and the filter rejects every row.
        (
            "SELECT * WHERE { ?x :few ?v ; :name ?n FILTER(STRLEN(?n) < 2) } \
             ORDER BY ?v LIMIT 10",
            true,
        ),
        // Every value fails.
        (
            "SELECT * WHERE { ?x :val ?v ; :name ?n FILTER(STRENDS(STR(?v), \"x\")) } \
             ORDER BY ?v LIMIT 10",
            true,
        ),
        // A small pattern drives the plan: its first scan is cheaper than any
        // attempt.
        (
            "SELECT * WHERE { ?x :type :Rare ; :val ?v } ORDER BY DESC(?v) LIMIT 10",
            false,
        ),
        (
            "SELECT * WHERE { ?x :type :Rare ; :val ?v ; :name ?n } ORDER BY ?v LIMIT 10",
            false,
        ),
        // So many rows that an attempt needs more than an eighth.
        (
            "SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY ?v LIMIT 10000",
            false,
        ),
        // The keys of the rows are part of it.
        (
            "SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY ?v LIMIT 45",
            false,
        ),
    ] {
        let (work, all) = data.both(q);
        assert_eq!(work.best_first_runs, 0, "{q}");
        assert_eq!(work.best_first_work > 0, tried, "{q}: {work:?}");
        // (A row of the first scan costs 8.)
        assert!(work.best_first_work <= 20_000, "{q}: {work:?}");
        assert!(work.best_first_subjects <= 5_000, "{q}: {work:?}");
        // (A term that was tested is counted.)
        assert!(work.term_checks - all.term_checks <= 200, "{q}: {work:?}");
        let rest = EvalStats {
            best_first_work: 0,
            best_first_subjects: 0,
            term_checks: all.term_checks,
            ..work
        };
        assert_eq!(rest, all, "{q}: the full evaluation is the same");
    }
}

/// Conjuncts on the key lead the full evaluation to a part of the subjects,
/// where few values are to be tested for that: an attempt may cost an eighth of
/// what is left then, not of all.
#[test]
fn an_attempt_costs_little_beside_a_small_part_of_the_subjects() {
    let data = items(20_000);
    let q = |test: &str, order: &str| {
        format!(
            "SELECT * WHERE {{ ?x :level ?v ; :val ?w FILTER({test}) }} ORDER BY {order} LIMIT 10"
        )
    };
    data.warm(&q("?v < 95", "DESC(?v)"));
    // The attempt has to look at all subjects in reach, and finds nothing.
    for (levels, test, order) in [
        (1, "?v > 98 && ?v + ?w < 0", "DESC(?v)"),
        (2, "?v > 97 && ?v + ?w < 0", "DESC(?v)"),
        (2, "?v < 2 && ?v + ?w < 0", "?v"),
        (5, "10 < ?v && ?v < 16 && ?v + ?w < 0", "?v"),
        (20, "?v > 79 && ?v + ?w < 0", "DESC(?v)"),
        // (Ten of the few are not much less work than all.)
        (1, "?v = 7", "?v"),
    ] {
        let q = q(test, order);
        let (work, _) = data.both(&q);
        // (All levels are tested, and each is one of 200 subjects.)
        let least = 100 * 16 + levels * 200 * 16;
        assert_eq!(work.best_first_runs, 0, "{q}: {work:?}");
        assert!(work.best_first_work > 0, "{q}");
        // (The rest is for finding the reach, and the first values counted.)
        assert!(work.best_first_work <= least / 8 + 4000, "{q}: {work:?}");
    }
    // The triples of subjects that are not asked for are passed over: half the
    // subjects are little more than half the work of all.
    let q_half = "SELECT * WHERE { ?x :few 1 . ?x :val ?v . ?x :level ?w FILTER(?v + ?w < 0) }
         ORDER BY DESC(?v) LIMIT 10";
    data.warm("SELECT * WHERE { ?x :val ?v } ORDER BY ?v LIMIT 10");
    let (work, _) = data.both(q_half);
    assert_eq!(work.best_first_runs, 0, "{work:?}");
    assert!(work.best_first_work > 0, "{work:?}");
    let least = 10_000 * 8 + 20_000 / 2;
    assert!(work.best_first_work <= least / 8, "{work:?}");
    // Where all subjects of a level are looked up, for the second key, they are
    // not read if that costs more than is left.
    let (work, _) = data.both(&q("?v > 96", "?v ?x"));
    assert!(work.best_first_work > 0, "{work:?}");
    assert_eq!(work.best_first_subjects, 0, "{work:?}");
    // Where the subjects in reach are enough, the first of them will do. (With
    // 600 to a level that outweighs counting them.)
    let data = items(60_000);
    data.warm(&q("?v < 95", "DESC(?v)"));
    for (test, order) in [
        ("?v < 95", "DESC(?v)"),
        ("?v < 95", "?v"),
        ("?v > 80", "?v"),
        ("20 < ?v && ?v < 40", "DESC(?v)"),
        ("?v < 50 && ?v + ?w > 3000", "DESC(?v)"),
        // (All subjects of the first level are read, before ten are looked up.)
        ("?v < 95 && ?v > 9", "DESC(?v)"),
    ] {
        let q = q(test, order);
        let (work, _) = data.both(&q);
        assert_eq!(work.best_first_runs, 1, "{q}: {work:?}");
        assert!(work.best_first_subjects <= 620, "{q}: {work:?}");
    }
    // An equality that names the value needs no other.
    data.warm("SELECT * WHERE { ?x :name ?v } ORDER BY ?v LIMIT 10");
    for test in [
        "?v = \"n77\"",
        "?v IN (\"n77\", \"n78\")",
        "SAMETERM(?v, \"n5\")",
    ] {
        let q = format!("SELECT * WHERE {{ ?x :name ?v FILTER({test}) }} ORDER BY ?v LIMIT 10");
        assert_eq!(data.both(&q).0.best_first_work, 0, "{q}");
    }
}

/// An attempt that finds rows, but too few for what it may spend, sees that
/// after the first of them.
#[test]
fn an_attempt_that_will_not_do_ends_early() {
    let data = items(50_000);
    let odd = ["1", "3", "5", "7", "9"].map(|d| format!("!STRENDS(?n, \"{d}\")"));
    let half = format!(
        "SELECT * WHERE {{ ?x :val ?v ; :name ?n FILTER({}) }} ORDER BY DESC(?v) LIMIT 90",
        odd.join(" && ")
    );
    data.warm(&half);
    let (work, _) = data.both(&half);
    assert_eq!(work.best_first_runs, 0);
    // (It may cost 50,000, and a row costs 900.)
    assert!((1..=30_000).contains(&work.best_first_work), "{work:?}");
    // As many without the filter, or with one that drops few, are within reach.
    for q in [
        "SELECT * WHERE { ?x :val ?v ; :name ?n } ORDER BY DESC(?v) LIMIT 90",
        "SELECT * WHERE { ?x :val ?v ; :name ?n FILTER(!STRENDS(?n, \"33\")) } \
         ORDER BY DESC(?v) LIMIT 80",
    ] {
        let (work, _) = data.both(q);
        assert_eq!(work.best_first_runs, 1, "{q}: {work:?}");
        assert!(work.best_first_subjects <= 110, "{q}: {work:?}");
    }
}

/// Queries that would have no use for an order do not pay for one.
#[test]
fn an_order_nobody_can_use_is_not_made() {
    let data = items(20_000);
    for q in [
        "SELECT * WHERE { ?x :type :Rare ; :val ?v } ORDER BY DESC(?v) LIMIT 10",
        "SELECT * WHERE { ?x :val ?v } ORDER BY DESC(?v) LIMIT 16000",
        "SELECT * WHERE { ?x :val ?v ; :link ?l } ORDER BY DESC(?l) LIMIT 10000",
    ] {
        for _ in 0..50 {
            let (_, work) = data.run(q, BestFirst::Auto);
            assert_eq!(work.value_orders_made, 0, "{q}");
        }
    }
}

/// Where a solution that is left out would be missed, or its evaluation has
/// an effect, there is no attempt, whatever it might save.
#[test]
fn no_attempt_where_every_solution_counts() {
    let data = items(300);
    let runs = |q: &str| {
        let (_, work) = data.run(q, BestFirst::Always);
        (work.best_first_runs, work.best_first_work > 0)
    };
    let q = |body: &str| format!("SELECT * WHERE {{ {body} }} ORDER BY ?v LIMIT 5");
    assert_eq!(runs(&q("?x :val ?v ; :link ?l")), (1, true));
    assert_eq!(
        runs(&q("?x :val ?v ; :link ?l FILTER(?l != :x3)")),
        (1, true)
    );
    for body in [
        "?x :val ?v FILTER(RAND() < 2)",
        "?x :val ?v BIND(RAND() AS ?r)",
        "?x :val ?v BIND(BNODE() AS ?r)",
        "?x :val ?v FILTER(EXISTS { ?x :type :Rare })",
        "?x :val ?v OPTIONAL { ?x :type ?t }",
        "?x :val ?v MINUS { ?x :type ?t }",
        "{ ?x :val ?v } UNION { ?x :few ?v }",
        "{ ?x :val ?v } { ?x :type ?t }",
        "?x ?p ?v",
        "GRAPH ?g { ?x :val ?v }",
        "?x :type :Rare BIND(1 AS ?v)",
        "?x :val ?w BIND(?w AS ?v)",
    ] {
        assert_eq!(runs(&q(body)), (0, false), "{body}");
    }
    for q in [
        "SELECT DISTINCT ?v WHERE { ?x :few ?v } ORDER BY ?v LIMIT 5",
        "SELECT ?v WHERE { ?x :val ?v } LIMIT 5",
        "SELECT ?v WHERE { ?x :val ?v } ORDER BY ?v",
        "SELECT * WHERE { ?x :val ?v } ORDER BY STR(?v) LIMIT 5",
        "SELECT * WHERE { ?x :val ?v } ORDER BY (?v + 0) LIMIT 5",
        "SELECT ?v (COUNT(*) AS ?n) WHERE { ?x :few ?v } GROUP BY ?v ORDER BY ?v LIMIT 5",
        "SELECT (MIN(?v) AS ?m) WHERE { ?x :val ?v } ORDER BY ?m LIMIT 5",
        "CONSTRUCT { ?x :v ?v } WHERE { ?x :val ?v } ORDER BY ?v LIMIT 5",
    ] {
        assert_eq!(runs(q), (0, false), "{q}");
    }
}

/// The cut goes through values `ORDER BY` does not tell apart, from both ends:
/// the solutions that come first are taken, as by the full sort.
#[test]
fn ties_across_the_cut_are_those_of_the_full_sort() {
    let mut t = Vec::new();
    let sevens = ["7", "07", "+7"].map(|n| typed(n, "integer"));
    let sevens = [
        sevens.as_slice(),
        &[typed("7.0", "decimal"), typed("7e0", "double")],
    ]
    .concat();
    let instants = ["2020-01-01T00:00:00Z", "2020-01-01T01:00:00+01:00"];
    let instants = instants.map(|at| typed(at, "dateTime"));
    let nans = [typed("NaN", "double"), typed("NaN", "float")];
    for (pred, values) in [("a", &sevens[..]), ("b", &instants), ("c", &nans)] {
        for i in 0..40i64 {
            // (Ids of the values that tie, and of their subjects, in no order.)
            let x = iri(&format!("x{}", i * 13 % 40));
            t.push((
                x.clone(),
                iri(pred),
                values[i as usize % values.len()].clone(),
            ));
            t.push((x, iri(pred), int(i % 3 + 6)));
        }
    }
    let data = Data::new(&t, &[]);
    for pred in ["a", "b", "c"] {
        for key in ["?v", "DESC(?v)", "?v ?x", "DESC(?v) DESC(?x)"] {
            for limit in [1, 2, 5, 17, 39, 41, 60, 79, 80, 100] {
                let q = format!("SELECT * WHERE {{ ?x :{pred} ?v }} ORDER BY {key} LIMIT {limit}");
                let (rows, work) = data.run(&q, BestFirst::Always);
                assert_eq!(work.best_first_runs, 1, "{q}");
                assert_eq!(rows, data.full(&q), "{q}");
            }
        }
    }
}

/// `?x ?q :T` gives its solutions predicate by predicate. The first solutions of
/// the best value are then not those of its first subjects.
#[test]
fn a_plan_that_starts_in_the_order_of_predicates_is_run_as_it_is() {
    let mut t = vec![(iri("none"), iri("early"), iri("T"))];
    for i in 0..10_000i64 {
        // Every sixtieth item has the best value, every second one a kind.
        let v = if i % 60 == 0 { 0 } else { i };
        let kind = if i >= 9000 { "early" } else { "late" };
        if i % 2 == 0 {
            t.push((iri(&format!("x{i}")), iri(kind), iri("T")));
        }
        t.push((iri(&format!("x{i}")), iri("val"), int(v)));
        t.push((iri(&format!("x{i}")), iri("name"), int(i)));
    }
    let data = Data::new(&t, &[]);
    let q = |body: &str| format!("SELECT * WHERE {{ {body} }} ORDER BY ?v LIMIT 4");
    data.warm(&q("?x :val ?v"));
    for body in [
        "?x ?q :T . ?x :val ?v",
        "?x ?q :T . ?x :val ?v . ?x :name ?n",
    ] {
        let q = q(body);
        let full = data.full(&q);
        for mode in [
            BestFirst::Always,
            BestFirst::Within(100_000),
            BestFirst::Auto,
        ] {
            let (rows, work) = data.run(&q, mode);
            assert_eq!(
                (rows, work.best_first_work),
                (full.clone(), 0),
                "{mode:?}: {q}"
            );
        }
    }
    // With one predicate the order is that of the subjects.
    let q = q("?x :late :T . ?x :val ?v");
    let (rows, work) = data.run(&q, BestFirst::Within(100_000));
    assert_eq!((rows, work.best_first_runs), (data.full(&q), 1), "{work:?}");
}

// ---- cancellation ----------------------------------------------------------

/// A store that counts the subjects it hands out for a value, and raises a
/// cancel flag at one of them.
struct Watched<'a> {
    inner: &'a TripleStore,
    handed: Cell<u64>,
    raise_at: u64,
    flag: Arc<AtomicBool>,
}

impl TripleSource for Watched<'_> {
    fn for_each_s_by_po(&self, p: u32, o: u32, f: &mut IdVisitor<'_>) -> ControlFlow<()> {
        self.inner.for_each_s_by_po(p, o, &mut |s| {
            self.handed.set(self.handed.get() + 1);
            if self.handed.get() == self.raise_at {
                self.flag.store(true, Ordering::Relaxed);
            }
            f(s)
        })
    }
    fn value_order(&self, p: u32) -> Option<KeptOrder<'_>> {
        self.inner.value_order(p)
    }
    fn exists(&self, s: u32, p: u32, o: u32) -> bool {
        TripleSource::exists(self.inner, s, p, o)
    }
    fn po_by_s(&self, s: u32) -> Vec<(u32, u32)> {
        TripleSource::po_by_s(self.inner, s)
    }
    fn o_by_sp(&self, s: u32, p: u32) -> Vec<u32> {
        TripleSource::o_by_sp(self.inner, s, p)
    }
    fn p_by_so(&self, s: u32, o: u32) -> Vec<u32> {
        TripleSource::p_by_so(self.inner, s, o)
    }
    fn ps_by_o(&self, o: u32) -> Vec<(u32, u32)> {
        TripleSource::ps_by_o(self.inner, o)
    }
    fn s_by_po(&self, p: u32, o: u32) -> Vec<u32> {
        TripleSource::s_by_po(self.inner, p, o)
    }
    fn so_by_p(&self, p: u32) -> Vec<(u32, u32)> {
        TripleSource::so_by_p(self.inner, p)
    }
    fn subs_by_p(&self, p: u32) -> Vec<u32> {
        TripleSource::subs_by_p(self.inner, p)
    }
    fn objs_by_p(&self, p: u32) -> Vec<u32> {
        TripleSource::objs_by_p(self.inner, p)
    }
    fn subject_keys(&self) -> Vec<u32> {
        TripleSource::subject_keys(self.inner)
    }
    fn object_keys(&self) -> Vec<u32> {
        TripleSource::object_keys(self.inner)
    }
    fn triple_count(&self) -> u64 {
        TripleSource::triple_count(self.inner)
    }
    fn distinct_subjects(&self) -> usize {
        TripleSource::distinct_subjects(self.inner)
    }
    fn distinct_objects(&self) -> usize {
        TripleSource::distinct_objects(self.inner)
    }
    fn num_predicates(&self) -> usize {
        TripleSource::num_predicates(self.inner)
    }
    fn pred_card(&self, p: u32) -> usize {
        TripleSource::pred_card(self.inner, p)
    }
    fn pred_distinct_subj(&self, p: u32) -> usize {
        TripleSource::pred_distinct_subj(self.inner, p)
    }
    fn pred_distinct_obj(&self, p: u32) -> usize {
        TripleSource::pred_distinct_obj(self.inner, p)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        TripleSource::iter_all(self.inner)
    }
}

/// A cancel that lands in the middle of an attempt is reported, and seen soon,
/// also among the thousands of subjects of one value.
#[test]
fn a_cancelled_attempt_is_reported() {
    let data = items(20_000);
    let run = |q: &str, raise_at: u64| {
        let _mode = best_first_on_this_thread(BestFirst::Always);
        let store = Watched {
            inner: &data.store,
            handed: Cell::new(0),
            raise_at,
            flag: Arc::default(),
        };
        let result = Evaluator::new(&data.dict, &store)
            .with_cancel(Arc::clone(&store.flag))
            .evaluate(&parse(&format!("{PREFIX}{q}")).unwrap());
        (result, store.handed.get())
    };
    for (q, all) in [
        (
            "SELECT * WHERE { ?x :val ?v FILTER(STRENDS(STR(?v), \"77\")) } ORDER BY ?v LIMIT 100",
            100,
        ),
        ("SELECT * WHERE { ?x :few ?v } ORDER BY ?v LIMIT 10", 10_000),
        (
            "SELECT * WHERE { ?x :few ?v } ORDER BY ?v ?x LIMIT 10",
            10_000,
        ),
    ] {
        let (rows, handed) = run(q, u64::MAX);
        assert_eq!(rows.unwrap(), data.full(q), "{q}");
        assert!(handed >= all, "{q}: {handed}");
        for at in [1, 7, all / 2, all - 1] {
            let (result, handed) = run(q, at);
            assert!(matches!(result, Err(GStoreError::Cancelled)), "{q}, {at}");
            assert!(handed <= at + 1024, "{q}: {handed} after {at}");
        }
    }
}
