//! Data test: Top-K and early termination (docs/GAP_PLAN.md §3.4).
//!
//! The optimized evaluator (streaming LIMIT / ASK / EXISTS, bounded-heap
//! ORDER BY, DP-B) must return exactly what the full evaluation returns —
//! same rows, same order — for every query. The equivalence tests run many
//! randomized queries over many randomized small datasets three ways:
//! everything off ([`TopKOptions::NONE`]), the heap without DP-B, and
//! everything on. The other tests show the work actually shrinks, through
//! the evaluator's counters ([`EvalStats`]).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{DpbMode, EvalStats, TopKOptions};
use gstore::query::{Evaluator, FunctionRegistry, QueryResult, Value};
use gstore::store::{EarlyReader, IdVisitor, PairVisitor, TripleSource, TripleStore};
use gstore::GStoreError;

const EX: &str = "http://ex/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The heap without DP-B.
const HEAP_ONLY: TopKOptions = TopKOptions {
    early_termination: true,
    bounded_heap: true,
    dpb: DpbMode::Off,
};

/// DP-B wherever the shape allows, however small the data.
const FORCE_DPB: TopKOptions = TopKOptions {
    early_termination: true,
    bounded_heap: true,
    dpb: DpbMode::Always,
};

// ---- data ----------------------------------------------------------------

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
    fn pick<'x, T>(&mut self, xs: &'x [T]) -> &'x T {
        &xs[self.below(xs.len())]
    }
}

fn iri(local: &str) -> Term {
    Term::iri(format!("{EX}{local}"))
}

fn int(i: i64) -> Term {
    Term::typed_literal(i.to_string(), format!("{XSD}integer"))
}

/// A triple of terms.
type T3 = (Term, Term, Term);

/// A dataset: default graph plus named graphs, in id space.
struct Data {
    dict: Dictionary,
    store: TripleStore,
    named: BTreeMap<u32, TripleStore>,
}

impl Data {
    fn new(default: &[T3], named: &[(Term, Vec<T3>)]) -> Data {
        let mut dict = Dictionary::new();
        let ids = |dict: &mut Dictionary, triples: &[T3]| -> Vec<IdTriple> {
            triples
                .iter()
                .map(|(s, p, o)| {
                    IdTriple::new(
                        dict.intern_term(s),
                        dict.intern_predicate(&p.dict_key()),
                        dict.intern_term(o),
                    )
                })
                .collect()
        };
        let mut store = TripleStore::new();
        store.bulk_load(ids(&mut dict, default));
        let mut graphs = BTreeMap::new();
        for (g, triples) in named {
            let gid = dict.intern_term(g);
            let mut gs = TripleStore::new();
            gs.bulk_load(ids(&mut dict, triples));
            graphs.insert(gid, gs);
        }
        Data {
            dict,
            store,
            named: graphs,
        }
    }

    /// Evaluate `q` with `opts`; the result (errors as text) and the work done.
    fn run(&self, q: &str, opts: TopKOptions) -> (Result<QueryResult, String>, EvalStats) {
        let query = parse(q).unwrap_or_else(|e| panic!("parse error {e} in {q}"));
        let ev = Evaluator::new(&self.dict, &self.store)
            .with_named(&self.named)
            .with_topk_options(opts);
        let r = ev.evaluate(&query).map_err(|e| e.to_string());
        (r, ev.stats())
    }

    /// Run `q` fully, with the heap only, with the default optimizations
    /// and with DP-B forced; all four must agree. Returns the counters of
    /// the last two runs.
    fn check(&self, q: &str) -> Runs {
        let (full, _) = self.run(q, TopKOptions::NONE);
        let (heap, _) = self.run(q, HEAP_ONLY);
        let (all, auto) = self.run(q, TopKOptions::ALL);
        let (forced, always) = self.run(q, FORCE_DPB);
        assert_eq!(
            heap, full,
            "bounded heap / streaming differ from full evaluation:\n{q}"
        );
        assert_eq!(
            all, full,
            "optimized evaluation differs from full evaluation:\n{q}"
        );
        assert_eq!(
            forced, full,
            "forced DP-B differs from full evaluation:\n{q}"
        );
        Runs { auto, always }
    }
}

/// The counters of [`Data::check`]'s optimized runs.
struct Runs {
    /// With the default options.
    auto: EvalStats,
    /// With DP-B forced.
    always: EvalStats,
}

/// Which values the generator puts on `:val` / `:w`.
#[derive(Clone, Copy, PartialEq)]
enum Values {
    /// Small integers (many ties), as several integer datatypes/lexicals.
    Integers,
    /// Mostly integers, plus strings, decimals, doubles, booleans, IRIs,
    /// blank nodes, language-tagged strings and dateTimes.
    Mixed,
}

fn value(rng: &mut Rng, kind: Values) -> Term {
    let i = rng.below(9) as i64 - 4;
    if kind == Values::Integers || rng.chance(60) {
        return match rng.below(6) {
            0 => Term::typed_literal(format!("0{}", i.abs()), format!("{XSD}integer")),
            1 => Term::typed_literal(i.to_string(), format!("{XSD}int")),
            _ => int(i),
        };
    }
    match rng.below(9) {
        0 => Term::plain_literal(format!("s{}", rng.below(4))),
        1 => Term::typed_literal(format!("{i}.5"), format!("{XSD}decimal")),
        2 => Term::typed_literal(format!("{i}.25e0"), format!("{XSD}double")),
        3 => Term::typed_literal(
            if rng.chance(50) { "true" } else { "false" },
            format!("{XSD}boolean"),
        ),
        4 => iri(&format!("v{}", rng.below(3))),
        5 => Term::blank(format!("b{}", rng.below(3))),
        6 => Term::Literal {
            value: format!("t{}", rng.below(3)),
            datatype: None,
            lang: Some("en".into()),
        },
        7 => Term::typed_literal(
            format!("2020-01-0{}T00:00:00Z", 1 + rng.below(3)),
            format!("{XSD}dateTime"),
        ),
        _ => Term::typed_literal("x", format!("{EX}custom")),
    }
}

/// A random graph over `n` entities: types, values, and `:p0`..`:p2` links
/// (self-loops included); every predicate occurs at least once.
fn random_triples(rng: &mut Rng, n: usize, kind: Values) -> Vec<T3> {
    let e = |i: usize| iri(&format!("e{i}"));
    let mut t = Vec::new();
    for i in 0..n {
        if rng.chance(70) {
            t.push((e(i), iri("type"), iri(&format!("T{}", rng.below(2)))));
        }
        for _ in 0..rng.below(3) {
            t.push((e(i), iri("val"), value(rng, kind)));
        }
        if rng.chance(40) {
            t.push((e(i), iri("w"), value(rng, kind)));
        }
    }
    for _ in 0..(2 * n) {
        let p = format!("p{}", rng.below(3));
        t.push((e(rng.below(n)), iri(&p), e(rng.below(n))));
    }
    for p in ["p0", "p1", "p2", "type"] {
        t.push((e(0), iri(p), e(1 % n)));
    }
    t.push((e(1 % n), iri("val"), int(1)));
    t.push((e(0), iri("w"), int(2)));
    t.push((e(n - 1), iri("type"), iri("T0")));
    t.push((e(n / 2), iri("type"), iri("T1")));
    t
}

fn random_data(rng: &mut Rng, n: usize, kind: Values) -> Data {
    let default = random_triples(rng, n, kind);
    let named = vec![
        (iri("g1"), random_triples(rng, n / 2 + 1, kind)),
        (iri("g2"), random_triples(rng, n / 2 + 1, kind)),
    ];
    Data::new(&default, &named)
}

/// ` LIMIT n` with an optional ` OFFSET m` (sometimes OFFSET first).
fn slice(rng: &mut Rng) -> String {
    let limit = *rng.pick(&[0usize, 1, 1, 2, 3, 3, 5, 8, 20, 1000]);
    match rng.below(4) {
        0 => format!(" LIMIT {limit}"),
        1 => format!(" LIMIT {limit} OFFSET {}", rng.pick(&[0usize, 1, 2, 4, 50])),
        2 => format!(" OFFSET {} LIMIT {limit}", rng.pick(&[1usize, 3])),
        _ => format!(" LIMIT {limit}"),
    }
}

fn dir(rng: &mut Rng, key: &str) -> String {
    match rng.below(3) {
        0 => format!("DESC({key})"),
        1 => format!("ASC({key})"),
        _ => key.to_string(),
    }
}

/// A random SELECT / ASK / CONSTRUCT over the generator's vocabulary.
fn random_query(rng: &mut Rng) -> String {
    let wheres = [
        "{ ?a :p0 ?b . ?b :p1 ?c }",
        "{ ?a :p0 ?b . ?a :val ?x . ?b :val ?y }",
        "{ ?a :type ?t . OPTIONAL { ?a :val ?x } }",
        "{ ?a :type ?t . OPTIONAL { ?a :val ?x FILTER(?x != 0) } OPTIONAL { ?a :w ?y } }",
        "{ { ?a :p0 ?b } UNION { ?a :p1 ?b } ?b :val ?x }",
        "{ { ?a :p0 ?b } UNION { ?b :p2 ?a . ?a :val ?x } }",
        "{ ?a :val ?x . FILTER(?x > 0) }",
        "{ ?a :p0 ?b . ?b :val ?x . FILTER(?a != ?b) }",
        "{ ?a :val ?x . BIND(?x * 2 AS ?y) }",
        "{ ?a :type ?t . BIND(STR(?a) AS ?y) ?a :p0 ?b }",
        "{ VALUES ?t { :T0 :T1 } ?a :type ?t . ?a :val ?x }",
        "{ ?a :p0 ?b . VALUES (?b ?y) { (:e1 1) (:e2 UNDEF) (:e3 3) } }",
        "{ ?a :p0 ?b . MINUS { ?a :type :T1 } }",
        "{ ?a :val ?x . MINUS { ?a :p1 ?z } }",
        "{ ?a :p0 ?b . FILTER EXISTS { ?b :val ?z } }",
        "{ ?a :type ?t . FILTER NOT EXISTS { ?a :p2 ?z } }",
        "{ { SELECT ?a ?x WHERE { ?a :val ?x } ORDER BY DESC(?x) ?a LIMIT 4 } ?a :p0 ?b }",
        "{ { SELECT DISTINCT ?a WHERE { ?a :p0 ?z } LIMIT 3 } OPTIONAL { ?a :val ?x } }",
        "{ ?a :p0+ ?b . ?b :val ?x }",
        "{ ?a :p0/:p1 ?b }",
        "{ GRAPH ?g { ?a :p0 ?b . ?b :val ?x } }",
        "{ GRAPH :g1 { ?a :val ?x } ?a :type ?t }",
        "{ ?a :val ?x . ?a :w ?y }",
        "{ ?a ?p ?b . ?b :val ?x }",
        "{ ?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?a }",
        "{ ?a :val ?x . OPTIONAL { ?a :p0 ?b . ?b :val ?y } FILTER(!BOUND(?y) || ?y >= ?x) }",
        "{ ?a :p0 ?b . ?c :p1 ?d }",
        "{ }",
        "{ ?a :nope ?b }",
    ];
    let w = rng.pick(&wheres);
    let mut vars: Vec<&str> = ["?a", "?b", "?c", "?t", "?x", "?y", "?g", "?p"]
        .into_iter()
        .filter(|v| w.contains(v))
        .collect();
    if vars.is_empty() {
        vars.push("?a");
    }
    if w.contains('+') || w.contains('/') {
        // Property paths are evaluated through hash sets, so the order of
        // their solutions is not deterministic (two full evaluations can
        // differ): only a total ORDER BY makes such a query comparable.
        if rng.chance(20) {
            return format!("{PREFIX}ASK {w}");
        }
        let distinct = if rng.chance(30) { "DISTINCT " } else { "" };
        let keys: Vec<String> = vars.iter().map(|v| dir(rng, v)).collect();
        return format!(
            "{PREFIX}SELECT {distinct}* WHERE {w} ORDER BY {}{}",
            keys.join(" "),
            slice(rng)
        );
    }
    match rng.below(20) {
        0 => return format!("{PREFIX}ASK {w}"),
        1 => {
            let o = if rng.chance(50) {
                format!(" ORDER BY {}", dir(rng, vars.first().unwrap_or(&"?a")))
            } else {
                String::new()
            };
            return format!(
                "{PREFIX}CONSTRUCT {{ ?a :q ?x . ?a :r ?b }} WHERE {w}{o}{}",
                slice(rng)
            );
        }
        _ => {}
    }
    let distinct = if rng.chance(30) { "DISTINCT " } else { "" };
    let proj = match rng.below(4) {
        0 => "*".to_string(),
        1 if vars.len() >= 2 => format!("{} {}", vars[0], vars[vars.len() - 1]),
        2 if vars.contains(&"?x") => "?a (?x + 1 AS ?s) (STR(?a) AS ?n)".to_string(),
        _ => vars.first().unwrap_or(&"?a").to_string(),
    };
    let order = match rng.below(5) {
        0 => String::new(),
        1 => {
            let v = rng.pick(&vars).to_string();
            format!(" ORDER BY {}", dir(rng, &v))
        }
        2 => {
            let mut keys = Vec::new();
            for _ in 0..1 + rng.below(3) {
                let v = rng.pick(&vars).to_string();
                keys.push(dir(rng, &v));
            }
            format!(" ORDER BY {}", keys.join(" "))
        }
        3 if proj.contains("?s)") => format!(" ORDER BY {} ?a", dir(rng, "?s")),
        _ => format!(" ORDER BY {} {}", dir(rng, "STR(?a)"), dir(rng, "?x")),
    };
    let values = if rng.chance(10) {
        " VALUES ?t { :T0 }"
    } else {
        ""
    };
    format!(
        "{PREFIX}SELECT {distinct}{proj} WHERE {w}{order}{}{values}",
        slice(rng)
    )
}

// ---- equivalence ---------------------------------------------------------

/// `TOPK_SCALE=n` runs the randomized tests `n` times longer.
fn scale() -> usize {
    std::env::var("TOPK_SCALE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
}

/// `TOPK_SEED=n` changes the randomized tests' data and queries.
fn seed(base: u64) -> u64 {
    base ^ std::env::var("TOPK_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

#[test]
fn randomized_queries_match_full_evaluation() {
    let mut rng = Rng(seed(7));
    let mut total = EvalStats::default();
    for round in 0..40 * scale() {
        let kind = if round % 3 == 0 {
            Values::Integers
        } else {
            Values::Mixed
        };
        let n = 6 + rng.below(14);
        let data = random_data(&mut rng, n, kind);
        for _ in 0..40 {
            let q = random_query(&mut rng);
            let s = data.check(&q);
            total.streamed += s.auto.streamed;
            total.heap_topk += s.auto.heap_topk;
            total.dpb_topk += s.always.dpb_topk;
        }
    }
    // Every path ran many times.
    assert!(total.streamed > 200, "{total:?}");
    assert!(total.heap_topk > 200, "{total:?}");
    assert!(total.dpb_topk > 5, "{total:?}");
}

/// Shapes DP-B handles over integer data: each query must run through DP-B
/// and agree with the full evaluation, ties and offsets included.
const DPB_SHAPES: &[&str] = &[
    // star around ?c
    "?c :p0 ?a . ?c :p1 ?b . ?a :val ?x . ?b :val ?y",
    // chain, with the edge directions mixed
    "?a :p0 ?b . ?c :p1 ?b . ?a :val ?x . ?c :val ?y",
    // a constant restriction and a reversed edge
    "?a :type :T0 . ?b :p0 ?a . ?a :val ?x . ?b :val ?y",
    // two patterns on one tree edge
    "?a :p0 ?b . ?a :p2 ?b . ?a :val ?x . ?b :val ?y",
    // a predicate variable on a tree edge
    "?a ?p ?b . ?a :val ?x . ?b :val ?y",
    // a self-loop restriction
    "?a :p1 ?a . ?a :val ?x . ?a :p0 ?b . ?b :val ?y",
    // one scored variable (the other is a plain node)
    "?a :p0 ?b . ?b :w ?y . ?a :val ?x",
];

const DPB_KEYS: &[&str] = &[
    "?x + ?y",
    "?x + 2*?y",
    "2*?x - 3*?y + 5",
    "(?x - ?y) * 2",
    "-?x",
    "?y",
    "?x * -1 + 0*?y",
    "+?x - -?y",
];

fn dpb_query(rng: &mut Rng, shape: &str, key: &str) -> String {
    let filter = match rng.below(4) {
        0 => " FILTER(?x != 1)",
        1 => " FILTER(?a != ?b)",
        _ => "",
    };
    let (distinct, proj) = match rng.below(5) {
        0 => ("DISTINCT ", "?a".to_string()),
        1 => ("DISTINCT ", "?x ?y".to_string()),
        2 => ("", format!("?a ?b (({key}) AS ?score)")),
        _ => ("", "*".to_string()),
    };
    let mut order = dir(rng, &format!("({key})"));
    if rng.chance(40) {
        let extra = *rng.pick(&["?a", "?b", "STR(?x)"]);
        order += &format!(" {}", dir(rng, extra));
    }
    format!(
        "{PREFIX}SELECT {distinct}{proj} WHERE {{ {shape}{filter} }} ORDER BY {order}{}",
        slice(rng)
    )
}

#[test]
fn dpb_matches_full_evaluation_on_tree_shaped_bgps() {
    let mut rng = Rng(seed(11));
    let mut used = 0;
    let mut runs = 0;
    for _ in 0..30 * scale() {
        let n = 5 + rng.below(12);
        let data = random_data(&mut rng, n, Values::Integers);
        for _ in 0..25 {
            let shape = *rng.pick(DPB_SHAPES);
            let key = *rng.pick(DPB_KEYS);
            let q = dpb_query(&mut rng, shape, key);
            let s = data.check(&q);
            runs += 1;
            // LIMIT 0 is answered before choosing a strategy.
            if !q.contains("LIMIT 0") {
                assert_eq!(s.always.dpb_topk, 1, "DP-B was not used for:\n{q}");
                used += 1;
            }
        }
    }
    assert!(used > runs / 2, "{used} of {runs}");
}

#[test]
fn dpb_falls_back_when_values_are_not_integers() {
    // The same shapes over mixed values: whenever a non-integer value can
    // reach the key, the heap answers instead — with the same rows.
    let mut rng = Rng(seed(13));
    let (mut dpb, mut heap) = (0, 0);
    for _ in 0..25 * scale() {
        let n = 5 + rng.below(12);
        let data = random_data(&mut rng, n, Values::Mixed);
        for _ in 0..20 {
            let shape = *rng.pick(DPB_SHAPES);
            let key = *rng.pick(DPB_KEYS);
            let s = data.check(&dpb_query(&mut rng, shape, key));
            dpb += s.always.dpb_topk;
            heap += s.always.heap_topk;
        }
    }
    assert!(heap > 50, "heap fallback used {heap} times");
    assert!(
        dpb > 0,
        "DP-B still used where the reachable values are integers"
    );
}

#[test]
fn dpb_declines_shapes_it_does_not_handle() {
    let mut rng = Rng(17);
    let data = random_data(&mut rng, 12, Values::Integers);
    for q in [
        // a cycle
        "SELECT * WHERE { ?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?a . ?a :val ?x . ?c :val ?y } ORDER BY (?x + ?y) LIMIT 3",
        // disconnected
        "SELECT * WHERE { ?a :val ?x . ?b :val ?y } ORDER BY (?x + ?y) LIMIT 3",
        // a non-linear key
        "SELECT * WHERE { ?a :p0 ?b . ?a :val ?x . ?b :val ?y } ORDER BY (?x * ?y) LIMIT 3",
        // a decimal coefficient
        "SELECT * WHERE { ?a :p0 ?b . ?a :val ?x . ?b :val ?y } ORDER BY (?x + 0.5 * ?y) LIMIT 3",
        // a key variable outside the BGP
        "SELECT * WHERE { ?a :val ?x . BIND(?x AS ?y) } ORDER BY (?x + ?y) LIMIT 3",
        // a predicate variable used twice
        "SELECT * WHERE { ?a ?p ?b . ?b ?p ?c . ?a :val ?x } ORDER BY ?x LIMIT 3",
        // OPTIONAL is not a BGP
        "SELECT * WHERE { ?a :val ?x OPTIONAL { ?a :w ?y } } ORDER BY ?x LIMIT 3",
        // a constant key
        "SELECT * WHERE { ?a :val ?x } ORDER BY (0 * ?x) LIMIT 3",
    ] {
        let q = format!("{PREFIX}{q}");
        let s = data.check(&q);
        assert_eq!(s.always.dpb_topk, 0, "{q}");
        assert_eq!(s.always.heap_topk, 1, "{q}");
    }
}

#[test]
fn order_by_ties_unbound_and_mixed_types_keep_the_full_sort_order() {
    // Every kind of term on one key, with duplicates: SPARQL's order
    // (unbound < blank < IRI < literals) and the stable order of ties.
    let mut t = Vec::new();
    let vals = [
        int(3),
        int(-1),
        int(3),
        Term::plain_literal("a"),
        Term::blank("z"),
        iri("v"),
        Term::typed_literal("2.5", format!("{XSD}decimal")),
        Term::typed_literal("NaN", format!("{XSD}double")),
        Term::typed_literal("true", format!("{XSD}boolean")),
        Term::plain_literal("a"),
        int(3),
    ];
    for (i, v) in vals.iter().enumerate() {
        t.push((iri(&format!("e{i}")), iri("val"), v.clone()));
        t.push((iri(&format!("e{i}")), iri("type"), iri("T")));
    }
    t.push((iri("e20"), iri("type"), iri("T"))); // no :val → unbound key
    t.push((iri("e21"), iri("type"), iri("T")));
    let data = Data::new(&t, &[]);
    for order in [
        "?v",
        "DESC(?v)",
        "?v DESC(?e)",
        "DESC(?v) ?e",
        "STR(?v)",
        "(?v + 1)",
    ] {
        for slice in [
            "LIMIT 1",
            "LIMIT 3",
            "LIMIT 4 OFFSET 2",
            "LIMIT 100",
            "OFFSET 11 LIMIT 5",
        ] {
            for distinct in ["", "DISTINCT "] {
                data.check(&format!(
                    "{PREFIX}SELECT {distinct}?v WHERE {{ ?e :type :T OPTIONAL {{ ?e :val ?v }} }} \
                     ORDER BY {order} {slice}"
                ));
                data.check(&format!(
                    "{PREFIX}SELECT {distinct}?e ?v WHERE {{ ?e :type :T OPTIONAL {{ ?e :val ?v }} }} \
                     ORDER BY {order} {slice}"
                ));
            }
        }
    }
}

// ---- early termination ---------------------------------------------------

/// `n` chains `:sI :p :oI . :oI :q vJ` (each `:oI` with `fan` values).
fn chains(n: usize, fan: usize) -> Data {
    let mut t = Vec::new();
    for i in 0..n {
        t.push((iri(&format!("s{i}")), iri("p"), iri(&format!("o{i}"))));
        t.push((iri(&format!("s{i}")), iri("type"), iri("S")));
        for j in 0..fan {
            t.push((iri(&format!("o{i}")), iri("q"), int((i * fan + j) as i64)));
        }
    }
    Data::new(&t, &[])
}

/// Run `q` fully and optimized; check they agree; return both counters.
fn compare(data: &Data, q: &str) -> (EvalStats, EvalStats) {
    let q = format!("{PREFIX}{q}");
    let (full, full_stats) = data.run(&q, TopKOptions::NONE);
    let (opt, opt_stats) = data.run(&q, TopKOptions::ALL);
    assert_eq!(opt, full, "{q}");
    (full_stats, opt_stats)
}

#[test]
fn limit_stops_the_join_early() {
    let data = chains(5000, 2);
    let (full, opt) = compare(&data, "SELECT * WHERE { ?s :p ?o . ?o :q ?v } LIMIT 3");
    assert!(full.bgp_bindings >= 10_000, "{full:?}");
    assert!(opt.bgp_bindings <= 10, "{opt:?}");
    assert_eq!(opt.streamed, 1);

    let (full, opt) = compare(
        &data,
        "SELECT * WHERE { ?s :p ?o . ?o :q ?v } LIMIT 2 OFFSET 7",
    );
    assert!(full.bgp_bindings >= 10_000);
    assert!(opt.bgp_bindings <= 30, "{opt:?}");

    // DISTINCT counts distinct rows: one ?s per two solutions.
    let (_, opt) = compare(
        &data,
        "SELECT DISTINCT ?s WHERE { ?s :p ?o . ?o :q ?v } LIMIT 4",
    );
    assert!(opt.bgp_bindings <= 20, "{opt:?}");
}

#[test]
fn ask_stops_at_the_first_solution() {
    let data = chains(5000, 2);
    let (full, opt) = compare(&data, "ASK { ?s :p ?o . ?o :q ?v . FILTER(?v >= 0) }");
    assert!(full.bgp_bindings >= 10_000);
    assert!(opt.bgp_bindings <= 4, "{opt:?}");
    let (_, opt) = compare(&data, "ASK { ?s :p ?o . ?o :q ?v . FILTER(?v < 0) }");
    assert!(
        opt.bgp_bindings >= 10_000,
        "no solution: everything is tried"
    );
}

#[test]
fn exists_stops_at_the_first_solution() {
    let data = chains(300, 40);
    let (full, opt) = compare(
        &data,
        "SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { ?o :q ?v } }",
    );
    // Full: every EXISTS enumerates all 40 values; optimized: one each.
    assert!(full.bgp_bindings >= 300 * 40, "{full:?}");
    assert!(opt.bgp_bindings <= 300 * 3, "{opt:?}");
}

#[test]
fn filter_bind_union_optional_minus_stream() {
    let data = chains(4000, 2);
    for (q, max) in [
        (
            "SELECT * WHERE { ?s :p ?o . ?o :q ?v FILTER(?v > 100) } LIMIT 2",
            400,
        ),
        (
            "SELECT * WHERE { ?s :p ?o . ?o :q ?v BIND(?v + 1 AS ?w) } LIMIT 2",
            10,
        ),
        (
            "SELECT * WHERE { { ?s :p ?o } UNION { ?o :q ?v } } LIMIT 3",
            10,
        ),
        ("SELECT * WHERE { ?o :q ?v } LIMIT 2 OFFSET 2", 10),
        ("SELECT ?s WHERE { GRAPH ?g { ?s :p ?o } } LIMIT 1", 10),
        // the OPTIONAL side is evaluated once, in full (8000 values)
        (
            "SELECT * WHERE { ?s :p ?o OPTIONAL { ?o :q ?v } } LIMIT 2",
            8000 + 10,
        ),
        // the MINUS side too (4000 types)
        (
            "SELECT * WHERE { ?s :p ?o MINUS { ?s :type :Nothing } } LIMIT 2",
            10,
        ),
        ("SELECT * WHERE { ?s :p ?o MINUS { ?o :q 5 } } LIMIT 2", 10),
    ] {
        let (full, opt) = compare(&data, q);
        assert!(opt.bgp_bindings <= max, "{q}: {opt:?} (full: {full:?})");
        assert!(
            full.bgp_bindings > opt.bgp_bindings || full.bgp_bindings <= 10,
            "{q}"
        );
    }
}

#[test]
fn construct_with_limit_streams_and_ranks() {
    let data = chains(3000, 2);
    let (full, opt) = compare(
        &data,
        "CONSTRUCT { ?s :r ?v } WHERE { ?s :p ?o . ?o :q ?v } LIMIT 3",
    );
    assert!(full.bgp_bindings >= 6000);
    assert!(opt.bgp_bindings <= 10, "{opt:?}");
    let (_, opt) = compare(
        &data,
        "CONSTRUCT { ?s :r ?v } WHERE { ?s :p ?o . ?o :q ?v } ORDER BY DESC(?v) LIMIT 3 OFFSET 1",
    );
    assert_eq!(opt.heap_topk, 1);
}

#[test]
fn graph_function_limit_pushdown_is_kept() {
    // Upstream's single-BGP LIMIT pushdown for graph functions: the function
    // sees only the first LIMIT solutions, now without computing the rest.
    let data = chains(2000, 1);
    let (full, opt) = compare(
        &data,
        "SELECT ?s (kHopReachable(?s, :o5, true, 1, {}) AS ?r) WHERE { ?s :p ?o } LIMIT 3",
    );
    assert!(full.bgp_bindings >= 2000);
    assert!(opt.bgp_bindings <= 5, "{opt:?}");
}

// ---- top-k -----------------------------------------------------------------

#[test]
fn order_by_limit_uses_a_bounded_heap() {
    let data = chains(3000, 2);
    for q in [
        "SELECT ?s ?v WHERE { ?s :p ?o . ?o :q ?v } ORDER BY DESC(?v) LIMIT 5",
        "SELECT ?s ?v WHERE { ?s :p ?o . ?o :q ?v } ORDER BY ?s DESC(?v) LIMIT 5 OFFSET 10",
        "SELECT DISTINCT ?s WHERE { ?s :p ?o . ?o :q ?v } ORDER BY DESC(?v) LIMIT 5",
        "SELECT ?s ((?v * 2) AS ?d) WHERE { ?s :p ?o . ?o :q ?v FILTER(?v > 10) } ORDER BY ?d LIMIT 5",
    ] {
        let (_, opt) = compare(&data, q);
        assert_eq!(opt.heap_topk + opt.dpb_topk, 1, "{q}");
    }
}

/// `centers` hubs, each with `fan` `:a`, `:b` and `:c` neighbours carrying
/// integer `:val`s: `centers · fan³` matches of the star query.
fn stars(centers: usize, fan: usize) -> Data {
    let mut t = Vec::new();
    let mut k = 0i64;
    for c in 0..centers {
        let hub = iri(&format!("h{c}"));
        t.push((hub.clone(), iri("type"), iri("Hub")));
        for arm in ["a", "b", "c"] {
            for j in 0..fan {
                let leaf = iri(&format!("{arm}{c}_{j}"));
                t.push((hub.clone(), iri(arm), leaf.clone()));
                k = (k * 7919 + 13) % 1000;
                t.push((leaf, iri("val"), int(k)));
            }
        }
    }
    Data::new(&t, &[])
}

#[test]
fn dpb_enumerates_only_the_best_matches() {
    let data = stars(20, 12); // 20 · 12³ = 34560 matches
    let q = "SELECT ?h ?x ?y ?z WHERE { ?h :type :Hub . ?h :a ?a . ?h :b ?b . ?h :c ?c . \
             ?a :val ?x . ?b :val ?y . ?c :val ?z } ORDER BY DESC(?x + 2*?y - ?z) ?h LIMIT 10";
    let (full, opt) = compare(&data, q);
    assert!(full.bgp_bindings >= 34_560, "{full:?}");
    assert_eq!(opt.dpb_topk, 1, "{opt:?}");
    assert_eq!(opt.bgp_bindings, 0, "DP-B does not run the joins: {opt:?}");
    assert!(opt.dpb_matches <= 40, "{opt:?}");
}

#[test]
fn dpb_auto_mode_skips_one_to_one_chains() {
    // As many matches as values: DP-B would read as much as the heap does,
    // so the default mode leaves the query to the heap; forced, DP-B gives
    // the same rows.
    let data = chains(2000, 1);
    let q =
        format!("{PREFIX}SELECT ?s ?v WHERE {{ ?s :p ?o . ?o :q ?v }} ORDER BY DESC(?v) LIMIT 5");
    let (auto_rows, auto) = data.run(&q, TopKOptions::ALL);
    let (forced_rows, forced) = data.run(&q, FORCE_DPB);
    let (full_rows, _) = data.run(&q, TopKOptions::NONE);
    assert_eq!(auto_rows, full_rows);
    assert_eq!(forced_rows, full_rows);
    assert_eq!((auto.dpb_topk, auto.heap_topk), (0, 1), "{auto:?}");
    assert_eq!((forced.dpb_topk, forced.heap_topk), (1, 0), "{forced:?}");
}

/// The store `inner`, adding up the entries of the lists read from it. As a
/// store over shards (`shards`) it declines the bounded counts.
struct Lists<'a> {
    inner: &'a TripleStore,
    shards: bool,
    /// Lists of a predicate's subjects or objects, or of an object's subjects.
    listed: Cell<usize>,
    /// Scans of a predicate by a reader that stops early.
    early: Cell<usize>,
}

impl<'a> Lists<'a> {
    fn new(inner: &'a TripleStore, shards: bool) -> Lists<'a> {
        Lists {
            inner,
            shards,
            listed: Cell::new(0),
            early: Cell::new(0),
        }
    }

    fn list(&self, ids: Vec<u32>) -> Vec<u32> {
        self.listed.set(self.listed.get() + ids.len());
        ids
    }
}

impl TripleSource for Lists<'_> {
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
        self.list(TripleSource::s_by_po(self.inner, p, o))
    }
    fn so_by_p(&self, p: u32) -> Vec<(u32, u32)> {
        TripleSource::so_by_p(self.inner, p)
    }
    fn subs_by_p(&self, p: u32) -> Vec<u32> {
        self.list(TripleSource::subs_by_p(self.inner, p))
    }
    fn objs_by_p(&self, p: u32) -> Vec<u32> {
        self.list(TripleSource::objs_by_p(self.inner, p))
    }
    fn subject_keys(&self) -> Vec<u32> {
        self.list(TripleSource::subject_keys(self.inner))
    }
    fn object_keys(&self) -> Vec<u32> {
        self.list(TripleSource::object_keys(self.inner))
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
    fn count_s_by_po_within(&self, p: u32, o: u32, limit: u64) -> Option<u64> {
        let n = self.inner.count_s_by_po_within(p, o, limit);
        n.filter(|_| !self.shards)
    }
    fn for_each_s_by_po(&self, p: u32, o: u32, f: &mut IdVisitor<'_>) -> ControlFlow<()> {
        TripleSource::for_each_s_by_po(self.inner, p, o, f)
    }
    fn for_each_so_by_p_early(
        &self,
        p: u32,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        self.early.set(self.early.get() + 1);
        TripleSource::for_each_so_by_p_early(self.inner, p, reader, f)
    }
}

#[test]
fn dpb_looks_at_a_key_before_it_lists_the_values() {
    // 1,100 hubs of one type with nine items each; an item has a name, a number
    // and a code (an integer, but for one in three).
    let mut t = Vec::new();
    for i in 0..1_100usize {
        let hub = iri(&format!("h{i}"));
        t.push((hub.clone(), iri("type"), iri("Hub")));
        for j in 0..9 {
            let item = iri(&format!("i{i}_{j}"));
            let n = (i * 9 + j) * 7919 % 9_900;
            let name = Term::plain_literal(format!("n{n}"));
            let num = int(n as i64);
            let code = if j % 3 == 0 { &name } else { &num };
            t.push((item.clone(), iri("code"), code.clone()));
            t.push((item.clone(), iri("name"), name));
            t.push((item.clone(), iri("num"), num));
            t.push((hub.clone(), iri("item"), item));
        }
    }
    let data = Data::new(&t, &[]);
    // What a query does, how many entries of lists it reads besides those the
    // heap reads without DP-B, and how often it reads the first pairs of a
    // predicate.
    let run = |q: &str, shards: bool| {
        let q = format!("{PREFIX}{q}");
        let (full, _) = data.run(&q, TopKOptions::NONE);
        let [(_, heap), (stats, all)] = [HEAP_ONLY, TopKOptions::ALL].map(|opts| {
            let lists = Lists::new(&data.store, shards);
            let ev = Evaluator::new(&data.dict, &lists).with_topk_options(opts);
            let rows = ev.evaluate(&parse(&q).unwrap()).map_err(|e| e.to_string());
            assert_eq!(rows, full, "{q}");
            (ev.stats(), lists)
        });
        let listed = all.listed.get().saturating_sub(heap.listed.get());
        (stats, listed, all.early.get())
    };

    // Two items of a hub: nine times as many matches as items, so the estimate
    // is for DP-B. But the key is a text: nothing is listed for it (at one time
    // all hubs and items were, sorted and joined, before the first text was
    // read), however the hubs are cut.
    let pairs = |p: &str| format!("?h :item ?i , ?j . ?i :{p} ?v . ?j :num ?w");
    for hubs in ["", "?h :type :Hub . "] {
        let q = format!(
            "SELECT ?h ?v WHERE {{ {hubs}{} }} ORDER BY DESC(?v) ?h LIMIT 5",
            pairs("name")
        );
        let (s, listed, _) = run(&q, false);
        assert_eq!((s.dpb_topk, s.heap_topk), (0, 1), "{q}: {s:?}");
        assert_eq!(listed, 0, "{q}");
    }
    // As many matches as values: not worth it whatever the values are, and
    // that is known without listing them.
    let q = "SELECT ?i WHERE { ?i :num ?v ; :name ?n } ORDER BY DESC(?v) ?n LIMIT 5";
    let (s, listed, _) = run(q, false);
    assert_eq!((s.dpb_topk, s.heap_topk), (0, 1), "{s:?}");
    assert_eq!(listed, 0);

    // Integers are ranked as before; so are the values of a predicate with
    // some integers, until one that is none turns up.
    for (p, dpb) in [("num", 1), ("code", 0)] {
        let q = format!(
            "SELECT ?h WHERE {{ {} }} ORDER BY DESC(?v + ?w) LIMIT 5",
            pairs(p)
        );
        let (s, listed, looks) = run(&q, false);
        assert_eq!((s.dpb_topk, looks), (dpb, 2), "{q}: {s:?}");
        assert!(listed >= 1_100, "{q}: {listed}");
    }

    // A store over shards is not asked for a predicate's first values (it
    // would gather all of them): the values are listed as before.
    let q = format!(
        "SELECT ?h WHERE {{ {} }} ORDER BY DESC(?v) LIMIT 5",
        pairs("num")
    );
    let (s, _, looks) = run(&q, true);
    assert_eq!((s.dpb_topk, looks), (1, 0), "{s:?}");
}

// ---- the heap's bound --------------------------------------------------------

/// WHERE clauses over the generator's vocabulary, each with variables a first
/// key can be made of: bound by the first, a middle or the last step of a
/// plan, on the left and on the right of the operators that pass the heap's
/// bound on, and by the ones that do not.
const BOUND_SHAPES: &[(&str, &[&str])] = &[
    ("?a :val ?x . ?a :p0 ?b", &["?x", "?a", "?b"]),
    ("?a :val ?x", &["?x", "?a"]),
    ("?a :p0 ?b . ?b :val ?x . ?b :p1 ?c", &["?x", "?a", "?c"]),
    (
        "?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?d . ?d :val ?x",
        &["?x", "?b", "?c"],
    ),
    ("?a :p0 ?b . ?b :p1 ?a . ?a :val ?x", &["?x", "?b"]),
    ("?a :p0 ?a . ?a :val ?x . ?a :p1 ?b", &["?a", "?x"]),
    ("?a :val ?x . ?b :w ?y", &["?x", "?y", "?a"]),
    ("?a :val ?x . ?a :p0 ?b FILTER(?x != 1)", &["?x", "?b"]),
    (
        "?a :val ?x . ?a :p0 ?b . ?b :val ?y FILTER(?x <= ?y)",
        &["?x", "?y"],
    ),
    (
        "?a :val ?x . ?a :p0 ?b FILTER(EXISTS { ?b :val ?z } || ?x > 0)",
        &["?x", "?b"],
    ),
    (
        "?a :val ?x . ?a :p0 ?b FILTER NOT EXISTS { ?b :type ?t }",
        &["?x", "?b"],
    ),
    ("?a :val ?x . ?a :p0 ?b FILTER(RAND() < 2)", &["?x", "?b"]),
    ("?a :val ?x OPTIONAL { ?a :p0 ?b }", &["?x", "?b", "?a"]),
    (
        "?a :type ?t OPTIONAL { ?a :val ?x } OPTIONAL { ?a :p0 ?b . ?b :w ?y }",
        &["?x", "?y", "?t"],
    ),
    (
        "?a :val ?x OPTIONAL { ?a :p0 ?b FILTER(?x > 0) }",
        &["?x", "?b"],
    ),
    ("?a :val ?x OPTIONAL { ?a :p0+ ?b }", &["?x"]),
    (
        "{ { ?a :val ?x } UNION { ?a :type ?t } } OPTIONAL { ?a :val ?x }",
        &["?x", "?t"],
    ),
    ("?a :val ?x . ?a :p0 ?b MINUS { ?b :p1 ?c }", &["?x", "?b"]),
    ("?a :val ?x MINUS { ?a :val ?x . ?a :w ?y }", &["?x", "?a"]),
    ("?a :val ?x MINUS { ?c :w ?y }", &["?x"]),
    (
        "{ ?a :val ?x . ?a :p0 ?b } UNION { ?a :w ?x }",
        &["?x", "?b"],
    ),
    ("{ ?a :val ?x } UNION { ?x ?p ?b }", &["?x", "?p"]),
    (
        "{ ?a :val ?x . ?a :p0 ?b } UNION { ?c ?a ?x }",
        &["?x", "?a"],
    ),
    ("?a :val ?x . ?a :p0 ?b BIND(?x + 1 AS ?y)", &["?x", "?y"]),
    (
        "?a :val ?x BIND(?x * -1 AS ?y) BIND(STR(?y) AS ?z) OPTIONAL { ?a :p0 ?b }",
        &["?z", "?y", "?x"],
    ),
    ("?a :val ?x . ?a :w ?z BIND(?x + ?z AS ?y)", &["?y", "?x"]),
    ("?a :val ?x BIND(RAND() < 2 AS ?y)", &["?x", "?y"]),
    (
        "?a :val ?x BIND(?x + 1 AS ?y) FILTER(?y != 2 && ?x != 0)",
        &["?x", "?y"],
    ),
    (
        "{ ?a :val ?x } UNION { ?a :w ?z } BIND(COALESCE(?x, 0) AS ?y)",
        &["?y", "?x"],
    ),
    ("GRAPH ?g { ?a :val ?x . ?a :p0 ?b }", &["?x", "?g", "?b"]),
    (
        "GRAPH ?g { ?a :val ?x BIND(?x + 1 AS ?y) OPTIONAL { ?a :p0 ?b } }",
        &["?x", "?y"],
    ),
    (
        "GRAPH :g1 { ?a :val ?x . ?a :p0 ?b } OPTIONAL { ?a :val ?y }",
        &["?x", "?y"],
    ),
    (
        "?a :val ?x . { { ?a :p0 ?b } UNION { ?a :p1 ?b } }",
        &["?x", "?b"],
    ),
    (
        "{ SELECT ?a ?x { ?a :val ?x } ORDER BY ?x ?a LIMIT 9 } ?a :p0 ?b",
        &["?x", "?b"],
    ),
    (
        "VALUES (?a ?x) { (:e1 1) (:e2 UNDEF) (:e3 3) (:e1 0) (:e0 -1) } ?a ?p ?b",
        &["?x", "?b"],
    ),
    ("?a :val ?x . ?a ?p ?b . ?b ?q ?c", &["?x", "?p", "?c"]),
    ("?a :val ?x . ?a ?p ?b . ?p ?q ?c", &["?x", "?p", "?c"]),
    (
        "{ ?a :val ?x . ?a :p0 ?b } { ?b :val ?y OPTIONAL { ?b :w ?z } }",
        &["?x", "?y", "?z"],
    ),
];

/// First keys: expressions of one variable, `?k`, which can be unbound or of
/// any kind.
const BOUND_KEYS: &[&str] = &[
    "?k",
    "?k",
    "?k",
    "STR(?k)",
    "(?k * 2)",
    "(-?k)",
    "(?k + ?k)",
    "ABS(?k)",
    "(?k = 1)",
    "(?k > 0 && ?k < 3)",
    "COALESCE(?k + 1, 0)",
    "IF(ISIRI(?k), 1, ?k)",
    "BOUND(?k)",
    "DATATYPE(?k)",
    "xsd:integer(?k)",
    "xsd:double(?k)",
    "(?k IN (1, 2, \"s1\"))",
    "RAND() < 2",
];

fn bound_query(rng: &mut Rng) -> String {
    let (w, vars) = *rng.pick(BOUND_SHAPES);
    let var = *rng.pick(vars);
    let mut key = rng.pick(BOUND_KEYS).replace("?k", var);
    // The key through SELECT aliases.
    let mut aliases = String::new();
    match rng.below(8) {
        0 => {
            aliases = format!(" ({key} AS ?key)");
            key = "?key".into();
        }
        1 => {
            aliases = format!(" ({key} AS ?key0) (COALESCE(?key0, 1) AS ?key)");
            key = "?key".into();
        }
        2 => aliases = " (BNODE() AS ?fresh)".into(),
        _ => {}
    }
    let mut order = dir(rng, &format!("({key})"));
    for _ in 0..rng.below(3) {
        let later = rng.pick(&["?a", "STR(?a)", "?x", "?b", "?c"]).to_string();
        order += &format!(" {}", dir(rng, &later));
    }
    let distinct = if rng.chance(35) && !aliases.contains("BNODE") {
        "DISTINCT "
    } else {
        ""
    };
    let proj = match rng.below(4) {
        0 => var.to_string(),
        1 => format!("?a {var}"),
        2 => "?a ?x ?b".into(),
        _ => "?a ?b ?c ?x ?y ?z ?t ?g".into(),
    };
    let limit = *rng.pick(&[1usize, 1, 2, 3, 5, 8, 20, 60, 1000]);
    let offset = *rng.pick(&[0usize, 0, 0, 1, 3]);
    let proj = if aliases.contains("BNODE") {
        // (Fresh labels cannot be compared: count the column in only.)
        format!("{proj} (ISBLANK(BNODE()) AS ?fresh)")
    } else {
        proj + &aliases
    };
    format!("{PREFIX}SELECT {distinct}{proj} WHERE {{ {w} }} ORDER BY {order} LIMIT {limit} OFFSET {offset}")
}

#[test]
fn a_full_heap_bounds_its_pattern_without_changing_a_row() {
    let mut rng = Rng(seed(23));
    let mut total = EvalStats::default();
    let mut dropping = 0;
    for round in 0..60 * scale() {
        let kind = if round % 3 == 0 {
            Values::Integers
        } else {
            Values::Mixed
        };
        let n = 6 + rng.below(40);
        let data = random_data(&mut rng, n, kind);
        for _ in 0..60 {
            let q = bound_query(&mut rng);
            let (full, _) = data.run(&q, TopKOptions::NONE);
            let (heap, stats) = data.run(&q, HEAP_ONLY);
            assert_eq!(heap, full, "the bounded heap differs:\n{q}");
            assert!(stats.bound_dropped <= stats.bound_checked, "{stats:?}");
            total.heap_topk += stats.heap_topk;
            total.bound_checked += stats.bound_checked;
            total.bound_dropped += stats.bound_dropped;
            dropping += usize::from(stats.bound_dropped > 0);
        }
    }
    assert!(total.heap_topk > 2000, "{total:?}");
    assert!(total.bound_dropped > 10_000, "{total:?}");
    assert!(dropping > 500, "{dropping}");
}

/// `n` items `:iJ` with `:val` J — in the order the scans give them — a
/// `:group` of 100 each, `fan` `:link`s to nodes of their own with a `:name`,
/// and a `:next` item.
fn items(n: usize, fan: usize) -> Data {
    let mut t = Vec::new();
    for i in 0..n {
        let item = iri(&format!("i{i}"));
        t.push((item.clone(), iri("val"), int(i as i64)));
        t.push((item.clone(), iri("group"), int((i / 100) as i64)));
        t.push((item.clone(), iri("next"), iri(&format!("i{}", (i + 1) % n))));
        for j in 0..fan {
            let node = iri(&format!("n{i}_{j}"));
            t.push((item.clone(), iri("link"), node.clone()));
            t.push((node, iri("name"), Term::plain_literal(format!("N{j}"))));
        }
    }
    Data::new(&t, &[(iri("g"), t.clone())])
}

/// Every operator that passes the bound on evaluates the rest of its pattern
/// for a small part of the solutions only — the full evaluation, and a heap
/// without the bound, do for all of them.
#[test]
fn the_bound_skips_the_joins_of_rows_that_cannot_win() {
    let data = items(2000, 6);
    // (WHERE, ORDER BY, the most partial solutions the BGPs may produce)
    let cases = [
        // the first step of a left-deep plan, with one and two after it
        ("?i :val ?v . ?i :link ?n", "?v", 500),
        ("?i :val ?v . ?i :link ?n . ?n :name ?m", "?v ?n", 500),
        // ties on the first key: the group of 100 is evaluated in full
        ("?i :group ?v . ?i :link ?n", "?v DESC(?n)", 1600),
        // the variable of the first step's subject, and an expression
        ("?i :val ?v . ?i :link ?n", "STRLEN(STR(?i)) ?v", 1600),
        ("?i :val ?v . ?i :link ?n", "(?v * 3 + 1) ?n", 500),
        ("?i :val ?v . ?i :link ?n", "xsd:decimal(?v) ?n", 500),
        // FILTER: pushed (the first step's 2000 rows are counted before it),
        // and left for the complete solutions
        ("?i :val ?v . ?i :link ?n FILTER(?v > 10)", "?v", 2100),
        (
            "?i :val ?v . ?i :link ?n FILTER(EXISTS { ?n :name ?m })",
            "?v",
            1500,
        ),
        // BIND above the pattern, and its variable as the key
        ("?i :val ?v . ?i :link ?n BIND(?v + 1 AS ?w)", "?v", 500),
        ("?i :val ?v . ?i :link ?n BIND(?v + 1 AS ?w)", "?w", 500),
        (
            "?i :val ?v . ?i :link ?n BIND(?v + 1 AS ?w) BIND(?w * 2 AS ?u) FILTER(?u > 5)",
            "?u",
            500,
        ),
        // UNION: each branch
        (
            "{ ?i :val ?v . ?i :link ?n } UNION { ?i :group ?v . ?i :link ?n }",
            "?v",
            2200,
        ),
        // GRAPH
        ("GRAPH :g { ?i :val ?v . ?i :link ?n }", "?v", 500),
        ("GRAPH ?g { ?i :val ?v . ?i :link ?n }", "?v", 500),
    ];
    for (w, order, most) in cases {
        for distinct in ["", "DISTINCT "] {
            let (full, opt) = compare(
                &data,
                &format!("SELECT {distinct}* WHERE {{ {w} }} ORDER BY {order} LIMIT 5 OFFSET 2"),
            );
            assert!(full.bgp_bindings >= 12_000, "{w}: {full:?}");
            assert_eq!(opt.heap_topk, 1, "{w}: {opt:?}");
            assert!(opt.bgp_bindings <= most, "{w}: {opt:?}");
            assert!(opt.bound_dropped >= 1500, "{w}: {opt:?}");
        }
    }
    // SELECT aliases as the key.
    let (_, opt) = compare(
        &data,
        "SELECT ?i (?v + 1 AS ?a) (?a * 2 AS ?b) WHERE { ?i :val ?v . ?i :link ?n } ORDER BY ?b LIMIT 5",
    );
    assert!(opt.bgp_bindings <= 500, "{opt:?}");
}

/// What runs for each left solution of an OPTIONAL or a MINUS, and for each
/// row a group of conjuncts starts with, runs for few of them.
#[test]
fn the_bound_reaches_the_left_side_and_the_start_rows() {
    let data = items(2000, 3);
    for (w, order) in [
        // the last step binds the variable, but there is work above
        ("?i :val ?v OPTIONAL { ?i :link ?n . ?n :name ?m }", "?v"),
        ("?i :next ?j . ?j :val ?v OPTIONAL { ?i :link ?n }", "?v ?n"),
        ("?i :val ?v MINUS { ?i :link ?n . ?n :name \"X\" }", "?v"),
        ("?i :val ?v MINUS { ?i :group 3 }", "?v"),
        // an OPTIONAL path walked from each left solution
        ("?i :val ?v OPTIONAL { ?i :next/:next ?j }", "?v"),
        ("?i :val ?v OPTIONAL { ?i :link|:next ?j }", "?v"),
        // groups: a UNION, a sub-SELECT, a path walked from the start rows
        (
            "?i :val ?v . { { ?i :link ?n } UNION { ?i :next ?n } }",
            "?v ?n",
        ),
        (
            "{ SELECT ?i ?v { ?i :val ?v } LIMIT 1999 } ?i :next/:next ?j",
            "?v",
        ),
        ("?i :val ?v . ?i :next/:next ?j", "?v"),
    ] {
        for distinct in ["", "DISTINCT "] {
            let (_, opt) = compare(
                &data,
                &format!("SELECT {distinct}* WHERE {{ {w} }} ORDER BY {order} LIMIT 5"),
            );
            assert_eq!(opt.heap_topk, 1, "{w}: {opt:?}");
            assert!(opt.bound_dropped >= 1900, "{w}: {opt:?}");
        }
    }
    // Fewer path walks and look-ups; the partial solutions show the latter.
    let (full, opt) = compare(
        &data,
        "SELECT * WHERE { ?i :val ?v . ?i :group ?g OPTIONAL { ?i :link ?n } } \
         ORDER BY ?v LIMIT 5",
    );
    assert!(full.bgp_bindings >= 10_000, "{full:?}");
    // The first step gives all 2000 items, the second their values.
    assert!(opt.bgp_bindings <= 2100, "{opt:?}");
}

/// A solution the FILTER conjuncts of the same step drop costs no look at its
/// key: a selective FILTER is cheaper than a key per value it is asked for.
#[test]
fn the_bound_is_checked_on_what_the_filters_let_through() {
    let data = items(3000, 2);
    for (w, order) in [
        ("?i :group ?g FILTER(?g = 3)", "?i"),
        ("?i :group ?g FILTER(?g IN (3, 4))", "?i"),
        ("?i :group ?g . ?i :link ?n FILTER(?g = 3)", "?i ?n"),
        ("?i :val ?v . ?i :link ?n FILTER(?v < 90)", "STR(?i)"),
        ("GRAPH :g { ?i :group ?g FILTER(?g = 3) }", "?i"),
    ] {
        let (_, opt) = compare(
            &data,
            &format!("SELECT * WHERE {{ {w} }} ORDER BY {order} LIMIT 5"),
        );
        assert!(opt.bound_checked > 0, "{w}: {opt:?}");
        // At most 200 items pass, with two links each.
        assert!(opt.bound_checked <= 400, "{w}: {opt:?}");
    }
}

/// Where the bound would change an answer, or a check would save nothing,
/// there is none.
#[test]
fn no_bound_where_a_dropped_row_could_be_seen() {
    let data = items(600, 2);
    for (q, why) in [
        (
            "SELECT * WHERE { ?i :group 2 OPTIONAL { ?i :val ?v } } ORDER BY ?v LIMIT 3",
            "bound on the right of an OPTIONAL only",
        ),
        (
            "SELECT * WHERE { { SELECT ?i ?v { ?i :val ?v . ?i :link ?n } LIMIT 900 } } ORDER BY ?v LIMIT 3",
            "one inside a sub-SELECT",
        ),
        (
            "SELECT ?i (RAND() < 2 AS ?r) WHERE { ?i :val ?v . ?i :link ?n } ORDER BY ?v ?r LIMIT 3",
            "a value per solution in the SELECT clause",
        ),
        (
            "SELECT DISTINCT ?i (ISBLANK(BNODE()) AS ?r) WHERE { ?i :val ?v . ?i :link ?n } ORDER BY ?v LIMIT 3",
            "a value per solution in the SELECT clause, DISTINCT",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n FILTER(RAND() < 2) } ORDER BY ?v LIMIT 3",
            "a value per solution in a FILTER",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n BIND(RAND() < 2 AS ?r) } ORDER BY ?v LIMIT 3",
            "a value per solution in a BIND",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :group ?g . ?i :link ?n } ORDER BY (?v + ?g) LIMIT 3",
            "two variables",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n } ORDER BY (EXISTS { ?i :group ?v }) LIMIT 3",
            "an EXISTS key",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n } ORDER BY ?v (EXISTS { ?i :group ?v }) LIMIT 3",
            "an EXISTS key later",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i ?p ?n } ORDER BY ?p LIMIT 3",
            "a predicate variable",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n } ORDER BY (1 + 1) LIMIT 3",
            "a constant",
        ),
        (
            "SELECT * WHERE { ?i :val ?v . ?i :link ?n } ORDER BY ?missing LIMIT 3",
            "a variable the pattern does not have",
        ),
        (
            "SELECT * WHERE { ?i :group 2 . ?i :val ?v } ORDER BY ?v LIMIT 3",
            "bound by the last step, nothing above",
        ),
    ] {
        let q = format!("{PREFIX}{q}");
        let (full, _) = data.run(&q, TopKOptions::NONE);
        let (heap, stats) = data.run(&q, HEAP_ONLY);
        assert_eq!(heap, full, "{why}: {q}");
        assert_eq!(stats.bound_checked, 0, "{why}: {q}: {stats:?}");
    }
}

/// A key that is an expression is not computed at the check when the rest of
/// the pattern loses most of the rows: without the bound it is computed for
/// the few that reach the heap.
#[test]
fn an_expression_key_is_not_checked_for_rows_the_joins_lose() {
    let data = items(4000, 2);
    // (The FILTER keeps the links of one item in twenty: 11, 31, …)
    let w = "?i :val ?v . ?i :link ?n FILTER(REGEX(STR(?n), \"[13579]1_[01]$\"))";
    for (key, checked) in [("?i", true), ("REPLACE(STR(?i), \"i\", \"\")", false)] {
        let q = format!("SELECT * WHERE {{ {w} }} ORDER BY {key} LIMIT 5");
        let (_, opt) = compare(&data, &q);
        assert_eq!(opt.heap_topk, 1, "{opt:?}");
        assert_eq!(opt.bound_checked > 0, checked, "{key}: {opt:?}");
    }
    // Every item reaches the heap: the expression is checked.
    let (_, opt) = compare(
        &data,
        "SELECT * WHERE { ?i :val ?v . ?i :link ?n } \
         ORDER BY REPLACE(STR(?i), \"i\", \"\") LIMIT 5",
    );
    assert!(opt.bound_dropped > 2000, "{opt:?}");
}

/// Rows arriving in improving order: nothing can be dropped, so the checks
/// pause, twice as long each time.
#[test]
fn checks_that_drop_nothing_pause() {
    let data = items(60_000, 1);
    let (_, opt) = compare(
        &data,
        "SELECT * WHERE { ?i :val ?v OPTIONAL { ?i :nothing ?n } } ORDER BY DESC(?v) LIMIT 5",
    );
    assert_eq!(opt.bound_dropped, 0, "{opt:?}");
    // Windows of 1024 checks, with pauses of 8192, 16384 and 32768 rows
    // between them.
    assert_eq!(opt.bound_checked, 3 * 1024, "{opt:?}");
    // The other direction drops (nearly) all, and never pauses.
    let (_, opt) = compare(
        &data,
        "SELECT * WHERE { ?i :val ?v OPTIONAL { ?i :nothing ?n } } ORDER BY ?v LIMIT 5",
    );
    assert_eq!(opt.bound_checked, 60_000 - 5, "{opt:?}");
    assert_eq!(opt.bound_dropped, 60_000 - 5, "{opt:?}");
}

/// Work above the check no longer runs for a dropped row, and neither do its
/// failures: a query can succeed that fails when every solution is
/// evaluated, as one with a `LIMIT` that stops early can.
#[test]
fn a_dropped_row_no_longer_fails_the_query() {
    // Item J reaches J pairs of duplicates over the path below: only the
    // items late in the order exceed the budget.
    let mut t = Vec::new();
    for i in 0..60 {
        let item = iri(&format!("i{i}"));
        t.push((item.clone(), iri("val"), int(i)));
        for j in 0..i {
            let hop = iri(&format!("h{i}_{j}"));
            t.push((item.clone(), iri("p"), hop.clone()));
            t.push((hop, iri("q"), iri("end")));
        }
    }
    let data = Data::new(&t, &[]);
    let run = |q: &str, opts: TopKOptions| {
        let q = parse(&format!("{PREFIX}{q}")).unwrap();
        Evaluator::new(&data.dict, &data.store)
            .with_topk_options(opts)
            .with_service_allowed(false)
            .with_path_max_duplicates(200)
            .evaluate(&q)
    };
    let rows = |r: gstore::Result<QueryResult>| match r {
        Ok(QueryResult::Select(rs)) => rs.rows.len(),
        other => panic!("{other:?}"),
    };
    let path = "SELECT ?v ?e WHERE { ?i :val ?v OPTIONAL { ?i :p/:q ?e } } ORDER BY ?v LIMIT 4";
    assert!(run(path, TopKOptions::NONE).is_err());
    assert_eq!(rows(run(path, TopKOptions::ALL)), 4);
    // Rows that do matter still fail the query.
    let worst = path.replace("ORDER BY ?v", "ORDER BY DESC(?v)");
    assert!(run(&worst, TopKOptions::NONE).is_err());
    assert!(run(&worst, TopKOptions::ALL).is_err());

    // An EXISTS that asks a forbidden SERVICE, from the tenth item on.
    let service = "SELECT ?v WHERE { ?i :val ?v FILTER(IF(?v < 9, true, \
                   EXISTS { SERVICE <http://example.invalid/sparql> { ?s ?p ?o } })) } \
                   ORDER BY ?v LIMIT 4";
    assert!(run(service, TopKOptions::NONE).is_err());
    assert_eq!(rows(run(service, TopKOptions::ALL)), 4);
    let service = service.replace("LIMIT 4", "LIMIT 10");
    assert!(run(&service, TopKOptions::NONE).is_err());
    assert!(run(&service, TopKOptions::ALL).is_err());
}

// ---- cancellation ----------------------------------------------------------

/// A function `STOP()` that raises the evaluator's cancel flag and is true.
fn cancelling(data: &Data, q: &str, opts: TopKOptions) -> Result<QueryResult, GStoreError> {
    let flag = Arc::new(AtomicBool::new(false));
    let raise = Arc::clone(&flag);
    let mut reg = FunctionRegistry::new();
    reg.register("STOP", move |_| {
        raise.store(true, Ordering::Relaxed);
        Some(Value::Bool(true))
    });
    let q = parse(&format!("{PREFIX}{q}")).unwrap();
    Evaluator::new(&data.dict, &data.store)
        .with_functions(reg)
        .with_cancel(flag)
        .with_topk_options(opts)
        .evaluate(&q)
}

#[test]
fn cancellation_is_reported_on_every_path() {
    let data = stars(4, 4);
    for q in [
        "SELECT * WHERE { ?h :a ?a . ?a :val ?x FILTER(STOP()) } LIMIT 5",
        "SELECT * WHERE { ?h :a ?a . ?a :val ?x FILTER(STOP()) } ORDER BY ?a LIMIT 5",
        "SELECT * WHERE { ?h :a ?a . ?a :val ?x FILTER(STOP()) } ORDER BY DESC(?x) LIMIT 5",
        "SELECT DISTINCT ?h WHERE { ?h :a ?a . ?a :val ?x FILTER(STOP()) } ORDER BY ?x LIMIT 5",
        "ASK { ?h :a ?a . ?a :val ?x FILTER(STOP() && ?x < 0) }",
        "CONSTRUCT { ?h :r ?x } WHERE { ?h :a ?a . ?a :val ?x FILTER(STOP()) } LIMIT 2",
    ] {
        for opts in [TopKOptions::ALL, FORCE_DPB, HEAP_ONLY, TopKOptions::NONE] {
            let r = cancelling(&data, q, opts);
            assert!(matches!(r, Err(GStoreError::Cancelled)), "{q}: {r:?}");
        }
    }
}

/// A cancel that lands after the WHERE clause — while projecting, ordering
/// by an expression, aggregating or testing HAVING — still fails the query.
/// An `EXISTS` evaluated after the flag is up finds nothing, so answering
/// `Ok` would hand out wrong values (and the query cache would keep them).
#[test]
fn a_cancel_after_the_where_clause_is_reported_not_answered() {
    let data = stars(4, 4);
    for q in [
        "SELECT ?h (STOP() AS ?s) (EXISTS { ?h :a ?x } AS ?e) WHERE { ?h :type :Hub }",
        "SELECT ?h (STOP() AS ?s) (EXISTS { ?h :a ?x } AS ?e) WHERE { ?h :type :Hub } ORDER BY ?h LIMIT 3",
        "SELECT ?h (EXISTS { ?h :a ?x } AS ?e) WHERE { ?h :type :Hub } ORDER BY (STOP()) ?h",
        "SELECT ?h (COUNT(*) AS ?n) WHERE { ?h :a ?x } GROUP BY ?h HAVING (STOP() && EXISTS { ?h :b ?y })",
        "SELECT ?h (SAMPLE(STOP()) AS ?s) (COUNT(*) AS ?n) WHERE { ?h :a ?x } GROUP BY ?h \
         HAVING (EXISTS { ?h :b ?y })",
        "SELECT (STOP() AS ?s) (NOT EXISTS { ?h :a ?x } AS ?e) WHERE { ?h :type :Hub } LIMIT 3",
    ] {
        for opts in [TopKOptions::ALL, FORCE_DPB, HEAP_ONLY, TopKOptions::NONE] {
            let r = cancelling(&data, q, opts);
            assert!(matches!(r, Err(GStoreError::Cancelled)), "{q}: {r:?}");
        }
    }
}

/// The database-level switch ([`gstore::Database::set_topk_options`]): it
/// reaches the database's queries (same rows either way) and clears the
/// query cache, so the next query really runs with the new options.
#[test]
fn database_switch_reaches_queries_and_clears_the_cache() {
    let mut db = gstore::Database::build_from_str(
        "topk-switch",
        "<http://ex/a> <http://ex/v> 3 . <http://ex/b> <http://ex/v> 1 . <http://ex/c> <http://ex/v> 2 .",
    )
    .unwrap();
    assert_eq!(db.topk_options(), TopKOptions::ALL);
    let q = "SELECT ?s ?v WHERE { ?s <http://ex/v> ?v } ORDER BY ?v LIMIT 2";
    let on = format!("{:?}", db.query(q).unwrap());
    assert_eq!(db.query_cache_len(), 1);
    db.set_topk_options(TopKOptions::NONE);
    assert_eq!(db.topk_options(), TopKOptions::NONE);
    assert_eq!(db.query_cache_len(), 0);
    let off = format!("{:?}", db.query(q).unwrap());
    assert_eq!(on, off);
    // Setting the same options again keeps the cache.
    db.set_topk_options(TopKOptions::NONE);
    assert_eq!(db.query_cache_len(), 1);
}
