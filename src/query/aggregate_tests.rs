//! Equivalence of the aggregation fast paths (module `aggregate`) with the
//! plain evaluation they replace: the plain grouping, `COUNT` decoding
//! every value and stable sort are kept here, as the reference; every
//! query of an adversarial battery runs over randomized data with them
//! (`PLAIN`, all Top-K options off) and with the fast paths under every
//! Top-K setting, and must return the same rows in the same order. The
//! work counters show the fast paths actually run.

use super::*;
use crate::dict::Dictionary;
use crate::model::IdTriple;
use crate::parser::sparql::parse;
use crate::store::TripleStore;

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The plain grouping (before `aggregate`): a key vector per solution
    /// in a hash map of member lists, groups in first-appearance order.
    pub(super) fn plain_group_solutions(
        &self,
        solutions: &[Binding],
        group_by: &[Expr],
        layout: &VarLayout,
    ) -> Groups {
        use std::collections::hash_map::Entry;
        let mut order: Vec<Vec<Option<u32>>> = Vec::new();
        let mut groups: HashMap<Vec<Option<u32>>, Vec<usize>> = HashMap::new();
        for (i, b) in solutions.iter().enumerate() {
            let key: Vec<Option<u32>> = group_by
                .iter()
                .map(|e| match e {
                    Expr::Var(v) => layout.index.get(v).and_then(|&vi| b[vi]),
                    e => self.eval_value(e, b, layout).map(|v| self.value_to_id(&v)),
                })
                .collect();
            match groups.entry(key.clone()) {
                Entry::Occupied(mut o) => o.get_mut().push(i),
                Entry::Vacant(v) => {
                    order.push(key);
                    v.insert(vec![i]);
                }
            }
        }
        if group_by.is_empty() && solutions.is_empty() {
            order.push(Vec::new());
            groups.insert(Vec::new(), Vec::new());
        }
        let mut members = Vec::new();
        let mut starts = vec![0];
        for key in &order {
            members.extend_from_slice(&groups[key]);
            starts.push(members.len());
        }
        Groups { members, starts }
    }

    /// The plain sort (before `aggregate`): every key computed per row,
    /// then a stable sort comparing them.
    pub(super) fn plain_sort_solutions(
        &self,
        solutions: &mut [Binding],
        order_by: &[OrderCondition],
        layout: &VarLayout,
    ) {
        let keys: Vec<Vec<_>> = solutions
            .iter()
            .map(|s| {
                order_by
                    .iter()
                    .map(|cond| order_key(&self.eval_value(&cond.expr, s, layout)))
                    .collect()
            })
            .collect();
        let mut perm: Vec<usize> = (0..solutions.len()).collect();
        perm.sort_by(|&a, &b| {
            for (k, cond) in order_by.iter().enumerate() {
                let ord = keys[a][k].cmp(&keys[b][k]);
                let ord = if cond.descending { ord.reverse() } else { ord };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        let sorted: Vec<Binding> = perm
            .iter()
            .map(|&i| std::mem::take(&mut solutions[i]))
            .collect();
        for (slot, b) in solutions.iter_mut().zip(sorted) {
            *slot = b;
        }
    }
}

/// Evaluates with the plain algorithms on this thread while it lives.
struct Plain;

impl Plain {
    fn on() -> Plain {
        PLAIN.with(|p| p.set(true));
        Plain
    }
}

impl Drop for Plain {
    fn drop(&mut self) {
        PLAIN.with(|p| p.set(false));
    }
}

/// SplitMix64: deterministic test data.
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

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

fn ex(local: &str) -> Term {
    Term::iri(format!("http://ex/{local}"))
}

fn typed(v: &str, dt: &str) -> Term {
    Term::typed_literal(v, format!("{XSD}{dt}"))
}

/// The objects the data draws from: IRIs, a plain literal with an IRI's
/// lexical form, language strings, numbers of every kind (equal values with
/// different terms, NaN, ±0, ±INF, a big integer), booleans, dates and
/// blank nodes.
fn objects() -> Vec<Term> {
    let mut v: Vec<Term> = (0..6).map(|i| ex(&format!("e{i}"))).collect();
    v.extend([
        Term::plain_literal("http://ex/e1"),
        Term::plain_literal("a"),
        Term::plain_literal("b"),
        Term::Literal {
            value: "a".into(),
            datatype: None,
            lang: Some("en".into()),
        },
        typed("1", "integer"),
        typed("01", "integer"),
        typed("2", "integer"),
        typed("-3", "integer"),
        typed("99999999999999999999", "integer"),
        typed("1.0", "decimal"),
        typed("1.50", "decimal"),
        typed("NaN", "double"),
        typed("INF", "double"),
        typed("-INF", "double"),
        typed("0.0e0", "double"),
        typed("-0.0e0", "double"),
        typed("1.5", "float"),
        typed("true", "boolean"),
        typed("2020-01-01T00:00:00Z", "dateTime"),
        Term::blank("b1"),
        Term::blank("b2"),
    ]);
    v
}

/// A randomized dataset: subjects `e0`…`e7`, predicates `:p :q :r :s`, the
/// [`objects`]; and a named graph `:g` with a few triples.
fn data(seed: u64, n: usize) -> (Dictionary, TripleStore, BTreeMap<u32, TripleStore>) {
    let mut rng = Rng(seed);
    let mut dict = Dictionary::new();
    let objs = objects();
    let preds = ["p", "q", "r", "s"];
    let triple = |dict: &mut Dictionary, rng: &mut Rng| {
        let s = ex(&format!("e{}", rng.below(8)));
        let p = ex(preds[rng.below(preds.len())]);
        // Skewed: low objects are common, so groups have many ties.
        let spread = 1 + rng.below(objs.len());
        let o = &objs[rng.below(spread)];
        IdTriple::new(
            dict.intern_term(&s),
            dict.intern_predicate(&p.dict_key()),
            dict.intern_term(o),
        )
    };
    let ids: Vec<IdTriple> = (0..n).map(|_| triple(&mut dict, &mut rng)).collect();
    let named_ids: Vec<IdTriple> = (0..n / 4).map(|_| triple(&mut dict, &mut rng)).collect();
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    let mut g = TripleStore::new();
    g.bulk_load(named_ids);
    let gid = dict.intern_term(&ex("g"));
    let mut named = BTreeMap::new();
    named.insert(gid, g);
    (dict, store, named)
}

/// The adversarial battery (without `PREFIX`); each is also run with the
/// solution modifiers of [`MODIFIERS`] appended (or put in place of a `$`,
/// before a trailing `VALUES`).
const SHAPES: &[&str] = &[
    // COUNT(*) alone: store counts, streamed counts.
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :nope ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(*) AS ?c) (COUNT(*) AS ?d) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?s }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?s }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?s ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { :e1 :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p :e1 }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?x }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :q ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o FILTER(isLiteral(?o)) }",
    "SELECT (COUNT(*) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p/:q ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s (:p|:q)+ ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { VALUES ?x { 1 2 3 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o MINUS { ?s :q ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { SELECT ?s WHERE { ?s :p ?o } LIMIT 3 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o BIND(BNODE() AS ?b) }",
    "SELECT DISTINCT (COUNT(*) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } HAVING (COUNT(*) > 3)",
    "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(*) AS ?c) (SUM(1) AS ?d) WHERE { ?s :p ?o }",
    // COUNT(?v) / COUNT(DISTINCT ?v) on ids.
    "SELECT (COUNT(?o) AS ?c) (COUNT(DISTINCT ?o) AS ?d) WHERE { ?s :p ?o }",
    "SELECT ?s (COUNT(?o) AS ?c) (COUNT(DISTINCT ?o) AS ?d) WHERE { ?s ?p ?o } GROUP BY ?s",
    "SELECT ?s (COUNT(?p) AS ?c) (COUNT(DISTINCT ?p) AS ?d) WHERE { ?s ?p ?o } GROUP BY ?s",
    "SELECT (COUNT(?x) AS ?c) (COUNT(DISTINCT ?x) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
    "SELECT (COUNT(?nope) AS ?c) WHERE { ?s :p ?o }",
    "SELECT ?o (COUNT(?x) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :q ?x } } GROUP BY ?o",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) (COUNT(?k) AS ?d) WHERE { ?s ?p ?o BIND(STR(?o) AS ?k) }",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) WHERE { ?s ?p ?o BIND(IF(isIRI(?o), ?o, STR(?o)) AS ?k) }",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) WHERE { VALUES ?k { \"a\" <http://ex/e1> \"http://ex/e1\" \"zz\" 1 01 } }",
    "SELECT (COUNT(DISTINCT ?p) AS ?c) WHERE { { SELECT ?p WHERE { ?s ?p ?o } } }",
    "SELECT ?s (COUNT(DISTINCT ?p) AS ?c) WHERE { ?s ?p ?o . ?o ?p ?x } GROUP BY ?s",
    "SELECT ?g (COUNT(?o) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g",
    // GROUP BY keys: one, two, three, expressions, unbound, mixed kinds.
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c)",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?o)",
    "SELECT ?s ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ?o ORDER BY ?c ?s",
    "SELECT ?s ?p ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o . ?s :q ?x } GROUP BY ?s ?p ?o ORDER BY DESC(?c) ?o",
    "SELECT ?k (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (STR(?o) AS ?k) ORDER BY ?k",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (DATATYPE(?o)) ORDER BY DESC(?c)",
    "SELECT ?x (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } } GROUP BY ?x ORDER BY DESC(?c) ?x",
    "SELECT ?x (COUNT(*) AS ?c) WHERE { { ?s :p ?x } UNION { ?s :q ?o } } GROUP BY ?x ORDER BY ?x",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY DESC(?c) ?p",
    "SELECT ?p (COUNT(DISTINCT ?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?p",
    "SELECT ?o (SUM(?o) AS ?t) (AVG(?o) AS ?a) (MIN(?o) AS ?lo) (MAX(?o) AS ?hi) \
     WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?t) ?o",
    "SELECT ?s (SAMPLE(?o) AS ?x) (GROUP_CONCAT(STR(?o); SEPARATOR=\",\") AS ?all) \
     WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o HAVING (COUNT(*) > 1) ORDER BY DESC(?c) ?o",
    "SELECT ?o WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(COUNT(?s)) ?o",
    "SELECT ?o ((COUNT(?s) * -1) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?n (STR(?o))",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (?c * 2) DESC(STR(?o))",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (xsd:string(?c)) ?o",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY (EXISTS { ?o :p ?z }) DESC(?c) ?o",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?c $ VALUES ?c { 1 2 3 }",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o $ \
     VALUES ?o { <http://ex/e1> \"a\" 1 UNDEF }",
    "SELECT ?o ?v (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?v DESC(?c) ?o $ \
     VALUES ?v { 1 2 }",
    "SELECT DISTINCT ?c WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) \
     ",
    "SELECT DISTINCT (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c)",
    "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s ?p ?o FILTER(isNumeric(?o)) } GROUP BY ?s \
     ORDER BY DESC(SUM(?o)) ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) (?o + 0)",
    "SELECT ?g ?s (COUNT(*) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g ?s ORDER BY DESC(?c) ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?nope DESC(?c) ?o",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o LIMIT 9 } } \
     GROUP BY ?s ORDER BY DESC(?c) ?s",
    // ORDER BY without grouping (the keyed sort).
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o ?s",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY DESC(?o) ?s",
    "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY ?p DESC(?s) ?o",
    "SELECT ?s ?o ?x WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } } ORDER BY ?x ?o",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY (STR(?o)) DESC(?s)",
    "SELECT ?s ?o (STR(?o) AS ?k) WHERE { ?s ?p ?o } ORDER BY ?k ?s",
    "SELECT * WHERE { ?s ?p ?o BIND(STR(?o) AS ?k) } ORDER BY DESC(?k) ?s ?p",
];

/// Solution modifiers appended to each shape.
const MODIFIERS: &[&str] = &[
    "",
    " LIMIT 3",
    " LIMIT 1 OFFSET 2",
    " LIMIT 0",
    " OFFSET 1",
    " LIMIT 5000",
];

const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The Top-K settings each query runs under.
const SETTINGS: [TopKOptions; 4] = [
    TopKOptions::NONE,
    TopKOptions {
        early_termination: true,
        bounded_heap: false,
        dpb: DpbMode::Off,
    },
    TopKOptions {
        early_termination: false,
        bounded_heap: true,
        dpb: DpbMode::Off,
    },
    TopKOptions::ALL,
];

fn run(
    dict: &Dictionary,
    store: &TripleStore,
    named: &BTreeMap<u32, TripleStore>,
    q: &str,
    opts: TopKOptions,
) -> (std::result::Result<QueryResult, String>, EvalStats) {
    let query = parse(q).unwrap_or_else(|e| panic!("parse error {e} in {q}"));
    let ev = Evaluator::new(dict, store)
        .with_named(named)
        .with_topk_options(opts);
    let r = ev.evaluate(&query).map_err(|e| e.to_string());
    (r, ev.stats())
}

#[test]
fn the_fast_paths_return_the_plain_rows_in_the_plain_order() {
    let mut checked = 0;
    for seed in 1..=6u64 {
        let (dict, store, named) = data(seed, 40 + 25 * seed as usize);
        for shape in SHAPES {
            for m in MODIFIERS {
                let q = if shape.contains('$') {
                    format!("{PREFIX}{}", shape.replace('$', m))
                } else {
                    format!("{PREFIX}{shape}{m}")
                };
                let expected = {
                    let _plain = Plain::on();
                    run(&dict, &store, &named, &q, TopKOptions::NONE).0
                };
                // BNODE() labels differ per evaluation: compare the rest.
                if shape.contains("BNODE") {
                    let got = run(&dict, &store, &named, &q, TopKOptions::ALL).0;
                    assert_eq!(got.is_ok(), expected.is_ok(), "{q}");
                    continue;
                }
                for opts in SETTINGS {
                    let (got, _) = run(&dict, &store, &named, &q, opts);
                    assert_eq!(got, expected, "seed {seed}, {opts:?}:\n{q}");
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 1000, "{checked} runs compared");
}

/// The fast paths' work counters, on one dataset.
fn stats_of(q: &str, opts: TopKOptions) -> (QueryResult, EvalStats) {
    let (dict, store, named) = data(7, 400);
    let (r, stats) = run(&dict, &store, &named, &format!("{PREFIX}{q}"), opts);
    (r.expect("query runs"), stats)
}

#[test]
fn count_star_over_one_pattern_reads_the_store_count() {
    for q in [
        "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o }",
        "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }",
    ] {
        let (fast, stats) = stats_of(q, TopKOptions::ALL);
        let (full, full_stats) = stats_of(q, TopKOptions::NONE);
        assert_eq!(fast, full, "{q}");
        assert_eq!(stats.bgp_bindings, 0, "{q}: no BGP was evaluated");
        assert_eq!(stats.streamed, 0, "{q}");
        assert!(full_stats.bgp_bindings > 50, "{q}: the full count binds");
    }
}

#[test]
fn count_star_over_a_join_streams_without_storing() {
    let q = "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?x }";
    let (fast, stats) = stats_of(q, TopKOptions::ALL);
    let (full, full_stats) = stats_of(q, TopKOptions::NONE);
    assert_eq!(fast, full);
    assert_eq!(stats.streamed, 1);
    assert_eq!(full_stats.streamed, 0);
}

#[test]
fn order_by_limit_after_group_by_keeps_a_heap() {
    let q =
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o LIMIT 3";
    let (fast, stats) = stats_of(q, TopKOptions::ALL);
    let (full, full_stats) = stats_of(q, TopKOptions::NONE);
    assert_eq!(fast, full);
    assert_eq!(stats.heap_topk, 1);
    assert_eq!(full_stats.heap_topk, 0);
    // Not when the heap would keep every group, nor with a key that has
    // effects, nor with DISTINCT.
    for q in [
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) LIMIT 500",
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (xsd:string(?c)) LIMIT 3",
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o \
         ORDER BY (EXISTS { ?o :p ?z }) LIMIT 3",
        "SELECT DISTINCT ?c WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) LIMIT 2",
    ] {
        let (_, stats) = stats_of(q, TopKOptions::ALL);
        assert_eq!(stats.heap_topk, 0, "{q}");
    }
}

#[test]
fn the_group_heap_pays_only_when_it_keeps_few_rows() {
    // Keeps every possible row: no heap.
    assert!(!group_heap_pays(10, 10));
    assert!(!group_heap_pays(11, 10));
    // Small heaps always pay.
    assert!(group_heap_pays(9, 10));
    assert!(group_heap_pays(HEAP_SMALL, 1_000_000));
    // Large ones only when they keep at most an eighth of the rows.
    assert!(group_heap_pays(2000, 16_000));
    assert!(!group_heap_pays(2000, 15_999));
}

#[test]
fn a_cancelled_streamed_count_reports_the_cancel() {
    let (dict, store, named) = data(9, 400);
    let q = parse(&format!(
        "{PREFIX}SELECT (COUNT(*) AS ?c) WHERE {{ ?s ?p ?o . ?o ?q ?x }}"
    ))
    .unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    let ev = Evaluator::new(&dict, &store)
        .with_named(&named)
        .with_cancel(cancel);
    assert!(matches!(ev.evaluate(&q), Err(GStoreError::Cancelled)));
}
