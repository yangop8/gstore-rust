//! `GROUP BY` over one triple pattern read from an index (module
//! `index_agg`): when the rule is taken (its work counters), how it reads
//! the groups and the subjects they are ordered by, and that it hears a
//! cancel. That its answers are those of the general path is checked by the
//! battery of `aggregate_tests` and, on every store, by
//! `tests/dt_index_aggregates.rs`.

use std::cell::{Cell, RefCell};

use super::*;
use crate::cluster::ShardedStore;
use crate::dict::{Dictionary, DiskTermSource};
use crate::model::IdTriple;
use crate::parser::sparql::parse;
use crate::store::group_counts::{keep_group_counts_from, KeptGroups, HEAD_GROUPS};
use crate::store::read_scope::{note_read_error, ReadScope};
use crate::store::TripleStore;

const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// A store with an index by object that keeps no subjects: it gives them
/// only when asked to, and records what it was asked.
#[derive(Default)]
struct Counters {
    store: TripleStore,
    /// The `first_subs` of each `object_counts`.
    asked: RefCell<Vec<bool>>,
    /// How many smallest subjects were looked up one by one.
    lookups: Cell<u32>,
    /// The groups' sizes it keeps, if it keeps any.
    kept: Option<KeptGroups>,
    /// The next `object_counts` gives the first half only: a read failed, or
    /// the query was cancelled meanwhile.
    fails: Cell<bool>,
    cancelled: Option<Arc<AtomicBool>>,
    /// It gives no subjects even when asked to.
    withholds: bool,
}

impl Counters {
    fn new(store: TripleStore) -> Counters {
        Counters {
            store,
            ..Counters::default()
        }
    }
    /// That keeps the groups' sizes of every query.
    fn keeping(store: TripleStore) -> Counters {
        Counters {
            kept: Some(KeptGroups::default()),
            ..Counters::new(store)
        }
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {$(
        fn $name(&self, $($arg: $t),*) -> $r {
            TripleSource::$name(&self.store, $($arg),*)
        }
    )*};
}

impl TripleSource for Counters {
    forward! {
        exists(s: u32, p: u32, o: u32) -> bool;
        po_by_s(s: u32) -> Vec<(u32, u32)>;
        o_by_sp(s: u32, p: u32) -> Vec<u32>;
        p_by_so(s: u32, o: u32) -> Vec<u32>;
        ps_by_o(o: u32) -> Vec<(u32, u32)>;
        s_by_po(p: u32, o: u32) -> Vec<u32>;
        so_by_p(p: u32) -> Vec<(u32, u32)>;
        subs_by_p(p: u32) -> Vec<u32>;
        objs_by_p(p: u32) -> Vec<u32>;
        subject_keys() -> Vec<u32>;
        object_keys() -> Vec<u32>;
        triple_count() -> u64;
        distinct_subjects() -> usize;
        distinct_objects() -> usize;
        num_predicates() -> usize;
        pred_card(p: u32) -> usize;
        pred_distinct_subj(p: u32) -> usize;
        pred_distinct_obj(p: u32) -> usize;
        iter_all() -> Vec<IdTriple>;
        count_so_by_p(p: u32) -> u64;
    }
    fn for_each_s_by_po(
        &self,
        p: u32,
        o: u32,
        f: &mut crate::store::IdVisitor<'_>,
    ) -> ControlFlow<()> {
        self.lookups.set(self.lookups.get() + 1);
        TripleSource::for_each_s_by_po(&self.store, p, o, f)
    }
    fn object_counts(&self, p: u32, first_subs: bool) -> Option<ObjectCounts> {
        self.asked.borrow_mut().push(first_subs);
        let first_subs = first_subs && !self.withholds;
        let mut runs: Vec<ObjectRun> = Vec::new();
        for o in TripleSource::objs_by_p(&self.store, p) {
            let subs = TripleSource::s_by_po(&self.store, p, o);
            runs.push(ObjectRun {
                obj: o,
                count: subs.len() as u32,
                first_sub: if first_subs { subs[0] } else { 0 },
            });
        }
        if self.fails.take() {
            runs.truncate(runs.len() / 2);
            match &self.cancelled {
                Some(cancel) => cancel.store(true, AtomicOrdering::SeqCst),
                None => note_read_error("no such page"),
            }
        }
        Some(ObjectCounts { runs, first_subs })
    }
    fn group_counts(
        &self,
        p: u32,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        match &self.kept {
            Some(kept) => kept.kept_or_made(0, u64::MAX, (p, side), firsts, make),
            None => make().map(Arc::new),
        }
    }
}

/// `:p` from `subjects` subjects, in no particular order, to numbers and
/// IRIs: object `i` has `sizes(i)` of them. Numbers come in pairs of equal
/// value (`"4"` and `"04"`), which tie as keys.
fn data(
    subjects: usize,
    objects: usize,
    sizes: impl Fn(usize) -> usize,
) -> (Dictionary, TripleStore) {
    let mut dict = Dictionary::new();
    let p = dict.intern_predicate("<http://ex/p>");
    let other = dict.intern_predicate("<http://ex/other>");
    let subs: Vec<u32> = (0..subjects)
        .map(|i| dict.intern_term(&Term::iri(format!("http://ex/s{i}"))))
        .collect();
    let mut ids = vec![IdTriple::new(subs[0], other, subs[0])];
    for i in 0..objects {
        // Later objects have smaller ids for some and larger for others.
        let o = match i % 3 {
            0 => Term::iri(format!("http://ex/o{}", objects - i)),
            j => {
                let lead = if j == 1 { "" } else { "0" };
                let number = format!("{lead}{}", 4 + i / 3);
                Term::typed_literal(number, "http://www.w3.org/2001/XMLSchema#integer")
            }
        };
        let o = dict.intern_term(&o);
        for j in 0..sizes(i) {
            ids.push(IdTriple::new(subs[(i * 7 + j * 11) % subjects], p, o));
        }
    }
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    (dict, store)
}

fn eval<S: TripleSource>(
    dict: &Dictionary,
    store: &S,
    q: &str,
    opts: TopKOptions,
) -> (std::result::Result<QueryResult, String>, EvalStats) {
    let q = parse(&format!("{PREFIX}{q}")).unwrap_or_else(|e| panic!("{e}: {q}"));
    let ev = Evaluator::new(dict, store).with_topk_options(opts);
    let r = ev.evaluate(&q).map_err(|e| e.to_string());
    (r, ev.stats())
}

/// Which queries read their groups from an index: no solution is produced,
/// and no heap is kept; the others are evaluated as before.
#[test]
fn groups_of_one_pattern_come_from_the_index() {
    let (dict, store) = data(13, 30, |i| 1 + i % 5);
    let taken = [
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o",
        "?o (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 3",
        "?s (COUNT(?o) AS ?n) WHERE { ?s :p ?o } GROUP BY ?s HAVING (COUNT(*) > 2) ORDER BY ?n",
        "?p (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY DESC(?n)",
        "?o WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (STR(?o)) (COUNT(?s) + 1) LIMIT 2 OFFSET 3",
        "DISTINCT (COUNT(*) AS ?n) (?n * 2 AS ?m) WHERE { ?s :p ?o } GROUP BY ?o",
        // No such predicate: no group (without GROUP BY there would be one).
        "?o (COUNT(*) AS ?n) WHERE { ?s :nope ?o } GROUP BY ?o",
        "?s (COUNT(*) AS ?n) WHERE { ?s :nope ?o } GROUP BY ?s HAVING (COUNT(*) = 0)",
    ];
    let not_taken = [
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o HAVING (?n > 1)",
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o HAVING (isIRI(?o))",
        "?o (SUM(1) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o",
        "?o (COUNT(STR(?s)) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o",
        "?o (COUNT(DISTINCT *) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o",
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?s",
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (xsd:string(?n))",
        "?o (COUNT(*) AS ?n) (BNODE() AS ?b) WHERE { ?s :p ?o } GROUP BY ?o",
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o VALUES ?n { 1 }",
        "?o ?s WHERE { ?s :p ?o } GROUP BY ?o ?s",
        "?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o",
        "?p (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?p",
        "?s (COUNT(*) AS ?n) WHERE { ?s :p ?s } GROUP BY ?s",
        "?o (COUNT(*) AS ?n) WHERE { ?s :p ?o FILTER(isIRI(?o)) } GROUP BY ?o",
        "?o (COUNT(*) AS ?n) WHERE { :s1 :p ?o } GROUP BY ?o",
        // An error, reported by the general path.
        "?s (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o",
    ];
    for (queries, rule) in [(&taken[..], 1), (&not_taken[..], 0)] {
        for q in queries {
            let q = format!("SELECT {q}");
            let (fast, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
            let (full, full_stats) = eval(&dict, &store, &q, TopKOptions::NONE);
            if !q.contains("BNODE") {
                assert_eq!(fast, full, "{q}");
            }
            assert_eq!(stats.index_groups, rule, "{q}");
            if rule == 1 {
                assert_eq!((stats.bgp_bindings, stats.heap_topk), (0, 0), "{q}");
            }
            assert_eq!(full_stats.index_groups, 0, "{q}");
        }
    }
    let q = format!("SELECT {}", taken[6]);
    match eval(&dict, &store, &q, TopKOptions::ALL).0.unwrap() {
        QueryResult::Select(set) => assert!(set.rows.is_empty()),
        r => panic!("{r:?}"),
    }
}

/// The rules for long predicates apply to short ones too, in this thread, until
/// it is dropped.
struct KeepAll(u64);

impl KeepAll {
    fn new() -> KeepAll {
        KeepAll(keep_group_counts_from(0))
    }
}

impl Drop for KeepAll {
    fn drop(&mut self) {
        keep_group_counts_from(self.0);
    }
}

/// `S` in the queries below: the groups of `:p` by object, with their sizes.
const COUNTED: &str = "SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o";

/// An aggregate over the counts of a sub-`SELECT` is computed from the sizes
/// of its groups when it is one of the kinds that can be, with the rows of the
/// evaluation; each query next to those falls through.
#[test]
fn aggregates_of_group_counts_come_from_the_sizes() {
    let (dict, store) = data(13, 45, |i| 1 + i * i % 7);
    let taken = [
        "(COUNT(*) AS ?k) { { S } }",
        "(AVG(?n) AS ?a) (SUM(?n) AS ?t) (COUNT(?n) AS ?k) { { S } }",
        "(MIN(?n) AS ?a) (MAX(?n) AS ?b) (COUNT(DISTINCT ?n) AS ?k) (MIN(DISTINCT ?n) AS ?c) { { S } }",
        "(SUM(?n * 2 - 1) AS ?t) (MAX(STR(?n)) AS ?m) (SUM(-?n) / COUNT(*) AS ?x) { { S } }",
        "(SUM(?m) AS ?t) { { SELECT (COUNT(*) + 1 AS ?m) { ?s :p ?o } GROUP BY ?s } }",
        "?p (COUNT(*) AS ?k) { { SELECT (COUNT(*) AS ?p) { ?s ?q ?o } GROUP BY ?q } } GROUP BY ?p",
        // A variable that has no value, and no group at all.
        "(COUNT(?x) AS ?k) (COUNT(*) AS ?j) { { S } }",
        "(COUNT(*) AS ?k) (SUM(?n) AS ?t) (AVG(?n) AS ?a) (MIN(?n) AS ?m) { { S HAVING(COUNT(*) > 99) } }",
        "?n (COUNT(*) AS ?k) { { S HAVING(COUNT(*) > 99) } } GROUP BY ?n",
        // Histograms, in the order of the first groups or another one.
        "?n (COUNT(*) AS ?k) { { S } } GROUP BY ?n",
        "?n (COUNT(*) AS ?k) { { S } } GROUP BY ?n ORDER BY DESC(?k) LIMIT 2",
        "DISTINCT (COUNT(*) AS ?k) { { S } } GROUP BY ?n ORDER BY ?n",
        "(COUNT(*) AS ?k) (SUM(?n) AS ?t) { { S } } GROUP BY (?n > 2)",
        "?n (COUNT(*) AS ?k) { { S ORDER BY (?n > 2) } } GROUP BY ?n",
        "?n (COUNT(*) AS ?k) { { S ORDER BY DESC(?n > 2) (-?n < -5) } } GROUP BY ?n",
        // The order does not matter, or the size decides it.
        "(COUNT(*) AS ?k) (MAX(?n) AS ?m) { { S ORDER BY (STR(?o)) } }",
        "(SUM(?n) AS ?t) (COUNT(*) AS ?k) { { S ORDER BY DESC(?n) ?o LIMIT 7 } }",
        "(SUM(?n) AS ?t) (COUNT(*) AS ?k) { { S ORDER BY ?n OFFSET 5 } }",
        "?n (COUNT(*) AS ?k) { { S ORDER BY DESC(?n) (STR(?o)) LIMIT 21 OFFSET 8 } } GROUP BY ?n",
        "(COUNT(?n) AS ?k) { { S ORDER BY ?n LIMIT 0 } }",
        // Nothing is read: only how many groups there are.
        "(COUNT(*) AS ?k) { { S LIMIT 7 } }",
        "(COUNT(*) AS ?k) { { S ORDER BY DESC(?n) ?o LIMIT 9 OFFSET 40 } }",
        "(COUNT(*) AS ?k) (SUM(2) AS ?t) { { S ORDER BY ?o OFFSET 7 } } HAVING(COUNT(*) > 2)",
        "(COUNT(*) AS ?k) { { S ORDER BY (STR(?o)) OFFSET 99 } } GROUP BY ?x",
        // The first solution's `?n`.
        "(COUNT(*) AS ?k) { { S } } HAVING(?n > 3)",
        "(COUNT(*) AS ?k) { { S } } HAVING(?n < 3)",
        "(COUNT(*) AS ?k) { { S ORDER BY ?n } } HAVING(?n = 1 && COUNT(*) > 4)",
        "(COUNT(*) AS ?k) { { S ORDER BY DESC(?n) } } HAVING(?n = 1)",
        "(COUNT(*) AS ?k) { { S ORDER BY (?n < 4) } } HAVING(?n > 5)",
        "(COUNT(*) AS ?k) { { S } } GROUP BY (?n > 2) HAVING(?n != 5)",
        // Pure filters over the size.
        "(COUNT(*) AS ?k) { { S } FILTER(?n > 2) }",
        "?n (COUNT(*) AS ?k) { { S ORDER BY ?n LIMIT 30 } FILTER(?n > 2) FILTER(?n * ?n != 16) } GROUP BY ?n",
        "(COUNT(*) AS ?k) { { S } FILTER(?x) }",
        // An error, as in the evaluation.
        "?n (COUNT(*) AS ?k) { { S } }",
    ];
    let not_taken = [
        // The groups themselves are read.
        "(COUNT(?o) AS ?k) { { S } }",
        "(COUNT(DISTINCT *) AS ?k) { { S } }",
        "(MAX(STR(?o)) AS ?m) { { S } }",
        "(COUNT(*) AS ?k) { { S } FILTER(isIRI(?o)) }",
        "?o (COUNT(*) AS ?k) { { S } } GROUP BY ?o",
        "(COUNT(*) AS ?k) { { S } } HAVING(isIRI(?o))",
        // Aggregates that a weight does not compute.
        "(SUM(DISTINCT ?n) AS ?t) { { S } }",
        "(AVG(DISTINCT ?n) AS ?t) { { S } }",
        "(SAMPLE(?n) AS ?t) { { S } }",
        "(GROUP_CONCAT(?n) AS ?t) { { S } }",
        "(GROUP_CONCAT(DISTINCT ?n) AS ?t) { { S } }",
        // Not integers by their form.
        "(SUM(?n / 2) AS ?t) { { S } }",
        "(SUM(?n * 1.5) AS ?t) { { S } }",
        "(AVG(STR(?n)) AS ?t) { { S } }",
        "(SUM(IF(?n > 2, ?n, 0)) AS ?t) { { S } }",
        "(SUM(?x) AS ?t) { { S } }",
        // Which groups are there, or which comes first, is not a matter of
        // the size.
        "(COUNT(*) AS ?k) (MAX(?n) AS ?m) { { S LIMIT 7 } }",
        "(COUNT(*) AS ?k) { { S LIMIT 7 } FILTER(?n > 2) }",
        "(COUNT(*) AS ?k) (MAX(?n) AS ?m) { { S OFFSET 7 } }",
        "(MAX(?n) AS ?m) { { S ORDER BY (?n > 2) LIMIT 7 } }",
        "(MAX(?n) AS ?m) { { S ORDER BY ?o LIMIT 7 } }",
        "?n (COUNT(*) AS ?k) { { S ORDER BY ?o } } GROUP BY ?n",
        "?n (COUNT(*) AS ?k) { { S ORDER BY (?n > 2) ?o } } GROUP BY ?n",
        "(COUNT(*) AS ?k) { { S ORDER BY ?o } } HAVING(?n > 3)",
        // More than the sub-SELECT.
        "(COUNT(*) AS ?k) { { S } ?s :other ?s }",
        "(COUNT(*) AS ?k) { { S } BIND(1 AS ?x) }",
        "?x (COUNT(*) AS ?k) { { S } } GROUP BY (?n > 2 AS ?x)",
        "(COUNT(*) AS ?k) { { S } } VALUES ?k { 45 }",
        "(COUNT(*) AS ?k) { { S VALUES ?n { 1 } } }",
        "(COUNT(*) AS ?k) { { SELECT DISTINCT (COUNT(*) AS ?n) { ?s :p ?o } GROUP BY ?o } }",
        "(COUNT(*) AS ?k) { { SELECT (COUNT(*) AS ?n) { ?s :p ?o } GROUP BY ?s ?o } }",
        "(COUNT(*) AS ?k) { { SELECT (COUNT(*) AS ?n) { ?s :p ?o } } }",
        "(COUNT(*) AS ?k) { { S } FILTER EXISTS { ?s :nope ?n } }",
        // An error, reported by the general path.
        "* { { S } } GROUP BY ?n",
    ];
    // In a store as small as this one a solution per group is cheaper.
    let small = taken[0].replace("{ S ", &format!("{{ {COUNTED} "));
    let (_, stats) = eval(&dict, &store, &format!("SELECT {small}"), TopKOptions::ALL);
    assert_eq!((stats.size_aggregates, stats.index_groups), (0, 1));
    let _keep = KeepAll::new();
    for (queries, rule) in [(&taken[..], 1), (&not_taken[..], 0)] {
        for q in queries {
            let q = format!("SELECT {}", q.replace("{ S ", &format!("{{ {COUNTED} ")));
            let (fast, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
            let (full, full_stats) = eval(&dict, &store, &q, TopKOptions::NONE);
            assert_eq!(fast, full, "{q}");
            assert_eq!(stats.size_aggregates, rule, "{q}");
            assert_eq!(full_stats.size_aggregates, 0, "{q}");
            if rule == 1 {
                // No group was put in order, and none became a solution.
                assert_eq!((stats.index_groups, stats.bgp_bindings), (0, 0), "{q}");
            }
        }
    }
}

/// Sums of any length: of integers whose sum has more than 64 bits, and of
/// ones that have themselves, for which the groups become solutions after all.
#[test]
fn sums_over_the_sizes_are_exact() {
    // Of one to five subjects.
    let (dict, store) = data(13, 45, |i| 1 + i * i % 7);
    let max = i64::MAX;
    let _keep = KeepAll::new();
    for (of, taken) in [
        (format!("{max}"), true),
        (format!("?n - {max}"), true),
        (format!("?n * {}", max / 5), true),
        (format!("?n * {}", max / 4), false),
        (format!("?n + {max}"), false),
        // (Only the value counts, not what is computed on the way.)
        (format!("-({max} + ?n) + {max}"), true),
        ("99999999999999999999".to_string(), false),
    ] {
        for tail in ["", "GROUP BY ?n", "GROUP BY (?n > 3)"] {
            let q = format!(
                "{PREFIX}SELECT (SUM({of}) AS ?t) (AVG({of}) AS ?a) (COUNT({of}) AS ?k) \
                 WHERE {{ {{ {COUNTED} }} }} {tail}"
            );
            let query = parse(&q).unwrap();
            for integer_division in [IntegerDivision::Decimal, IntegerDivision::Truncate] {
                let [(full, _), (got, stats)] = [TopKOptions::NONE, TopKOptions::ALL].map(|opts| {
                    let ev = Evaluator::new(&dict, &store)
                        .with_topk_options(opts)
                        .with_integer_division(integer_division);
                    (ev.evaluate(&query).unwrap(), ev.stats())
                });
                assert_eq!(got, full, "{q}");
                assert_eq!(stats.size_aggregates, u64::from(taken), "{q}");
            }
        }
    }
}

/// Named graphs are stores of their own, whose sizes are kept like the
/// default graph's.
#[test]
fn group_sizes_of_named_graphs_are_their_own() {
    let (mut dict, store) = data(401, 900, |i| 1 + i % 7);
    let mut named = BTreeMap::new();
    for g in 0..4 {
        let id = dict.intern_term(&Term::iri(format!("http://ex/g{g}")));
        let mut part = TripleStore::new();
        let kept = store.iter_all().filter(|t| t.sub % 4 >= g);
        part.bulk_load(kept.collect::<Vec<_>>());
        named.insert(id, part);
    }
    // Two are too small for their sizes to be kept, or used for a sum.
    let small = named.values().map(|part| part.triple_count() < 2048);
    assert_eq!(small.filter(|small| *small).count(), 2);
    let empty = TripleStore::new();
    for (q, by_size) in [
        (
            "SELECT ?g ?k ?t { GRAPH ?g { SELECT (COUNT(*) AS ?k) (SUM(?n) AS ?t) { { S } } } }",
            2,
        ),
        ("SELECT * { GRAPH ?g { S ORDER BY DESC(?n) LIMIT 5 } }", 0),
    ] {
        let q = q
            .replace("S }", &format!("{COUNTED} }}"))
            .replace("S ORDER", &format!("{COUNTED} ORDER"));
        let q = parse(&format!("{PREFIX}{q}")).unwrap();
        let ask = |options| {
            let ev = Evaluator::new(&dict, &empty)
                .with_named(&named)
                .with_topk_options(options);
            (ev.evaluate(&q).unwrap(), ev.stats())
        };
        let (full, _) = ask(TopKOptions::NONE);
        for _ in 0..2 {
            let (got, stats) = ask(TopKOptions::ALL);
            assert_eq!(got, full);
            assert_eq!(stats.size_aggregates + stats.index_groups, 4);
            assert_eq!(stats.size_aggregates, by_size);
        }
        let (_, stats) = ask(TopKOptions::ALL);
        assert!(
            (1..900 * 2).contains(&stats.counted_groups),
            "{}",
            stats.counted_groups
        );
    }
}

/// The predicates are asked for their counts one by one only in a store that
/// has enough triples for each predicate of the dictionary: a small named
/// graph under a dictionary of many predicates is scanned.
#[test]
fn few_triples_are_not_grouped_by_asking_every_predicate() {
    let q = "SELECT ?p (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?n";
    for (unused, rule) in [(0, 1), (200, 0)] {
        let (mut dict, store) = data(13, 30, |i| 1 + i % 5);
        for i in 0..unused {
            dict.intern_predicate(&format!("<http://ex/unused{i}>"));
        }
        let (got, stats) = eval(&dict, &store, q, TopKOptions::ALL);
        assert_eq!(stats.index_groups, rule, "{unused} unused predicates");
        assert_eq!(got, eval(&dict, &store, q, TopKOptions::NONE).0);
    }
}

/// Over shards a distinct-value statistic is a list to gather: it answers a
/// count, or takes an `OPTIONAL` away, only while the list is short. (A
/// single left solution would else have the whole predicate gathered.)
#[test]
fn long_lists_are_not_gathered_for_a_count() {
    for (objects, taken) in [(40, true), (STAT_PROBE_LIMIT as usize + 1, false)] {
        let (dict, store) = data(401, objects, |_| 1);
        let shards = ShardedStore::from_store(3, &store);
        // (query, whether a statistic answers it over shards, and whether
        // one takes its OPTIONAL away)
        let queries = [
            ("(COUNT(DISTINCT ?o) AS ?n) { ?s :p ?o }", taken, false),
            ("(COUNT(?o) AS ?n) { ?s :p ?o }", true, false),
            (
                "(COUNT(*) AS ?n) { :s0 :other ?c OPTIONAL { ?x :p ?c } }",
                taken,
                taken,
            ),
        ];
        for (q, counted, skipped) in queries {
            let q = format!("SELECT {q}");
            let full = eval(&dict, &store, &q, TopKOptions::NONE).0;
            let (got, stats) = eval(&dict, &shards, &q, TopKOptions::ALL);
            assert_eq!(got, full, "{q}");
            assert_eq!(
                (stats.index_counts, stats.skipped_optionals),
                (counted.into(), skipped.into()),
                "{objects} objects: {q}"
            );
            // A store that maintains its statistics always uses them.
            let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
            assert_eq!(got, full, "{q}");
            assert_eq!(stats.index_counts, 1, "{objects} objects: {q}");
        }
    }
}

/// The sizes come first: `HAVING` and the SELECT expressions are computed
/// for the sizes that can be shown, not for every one, when the groups are
/// ordered by their size, and once per size otherwise; and the rows are the
/// same wherever the cut falls.
#[test]
fn only_the_sizes_that_can_be_shown_are_computed() {
    // 120 sizes with two objects each.
    let (dict, store) = data(401, 240, |i| 1 + i / 2);
    let query = |having: &str, order: &str| {
        format!(
            "SELECT ?o (COUNT(*) AS ?n) (?n AS ?m) (?m * 2 AS ?t) WHERE {{ ?s :p ?o }} \
             GROUP BY ?o {having} ORDER BY {order}"
        )
    };
    for (having, order, sizes) in [
        ("", "DESC(?n) ?o LIMIT 6", 3),
        ("", "DESC(?n) ?o LIMIT 7", 4),
        ("", "?n LIMIT 5 OFFSET 4", 5),
        ("", "DESC(?m) DESC(?n) (STR(?o)) LIMIT 1", 1),
        ("", "DESC(COUNT(?s)) LIMIT 0", 0),
        ("HAVING (COUNT(*) < 100)", "DESC(?n) LIMIT 2", 22),
        ("HAVING (COUNT(*) > 200)", "DESC(?n) LIMIT 2", 120),
        ("", "DESC(?n) ?o", 120),
        // Not the size itself, or not at first.
        ("", "DESC(?t) ?o LIMIT 6", 120),
        ("", "?o ?n LIMIT 6", 120),
        ("", "(?n > 50) ?n ?o LIMIT 9", 120),
    ] {
        let q = query(having, order);
        let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
        assert_eq!((stats.index_groups, stats.group_sizes), (1, sizes), "{q}");
        assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
    }
}

/// The groups of the chosen sizes: when they are one run, they stay where they
/// were counted, and groups that are not the ones summed up are noticed — also
/// if there are more of a size than there is room for.
#[test]
fn counted_groups_are_taken_as_they_were_summed_up() {
    let (dict, store) = data(401, 40, |i| 1 + i % 4);
    let ev = Evaluator::new(&dict, &store);
    let p = dict.predicate_id("<http://ex/p>").unwrap();
    let chosen = |order: &str| {
        let q = format!(
            "{PREFIX}SELECT ?o (COUNT(*) AS ?n) WHERE {{ ?s :p ?o }} GROUP BY ?o \
             HAVING (COUNT(*) > 1) ORDER BY {order}"
        );
        let Ok(Query::Select(q)) = parse(&q) else {
            panic!("a SELECT");
        };
        let layout = VarLayout::build(&q.pattern);
        let plan = ev.lone_pattern(&q.pattern, &layout).unwrap();
        let gq = ev.group_query(&q, &q.pattern, plan, &layout).unwrap();
        let counts = GroupCounts::of(&ev.count_objects(p, 1 << 20), true, &|| false).unwrap();
        let chosen = ev.chosen_sizes(&gq, &counts, usize::MAX).unwrap();
        (counts, chosen)
    };
    let all = ev.count_objects(p, 1 << 20);
    let of_size = |g: &Group| (2..=4).contains(&g.n);
    let picked = all.iter().filter(|g| of_size(g)).count();
    assert_eq!(picked, 30);
    // (key, whether the groups stay in place, the runs)
    let one: Vec<_> = std::iter::once(0..30).collect();
    for (order, stay, runs) in [
        ("?o", true, one),
        ("?n", false, vec![0..10, 10..20, 20..30]),
    ] {
        let (counts, chosen) = chosen(order);
        assert_eq!(chosen.runs.len(), runs.len());
        let taken = |all: Vec<Group>| {
            let at = all.as_ptr();
            let groups = ev.groups_of(all, &counts, &chosen, &runs)?;
            Some((at == groups.as_ptr(), groups))
        };
        let (stayed, groups) = taken(all.clone()).unwrap();
        assert_eq!((stayed, groups.len()), (stay, 30), "{order}");
        for g in &groups {
            let size = counts.classes()[chosen.classes[g.n as usize]].size;
            assert!(all.contains(&Group { n: size, ..*g }), "{order}");
        }
        // One is missing; or its count is, in part: a group more of a size
        // chosen, and one less of another.
        let at = all.iter().position(|g| g.n == 4).unwrap();
        let mut less = all.clone();
        less.remove(at);
        assert!(taken(less).is_none(), "{order}");
        for n in [1, 5] {
            let mut other = all.clone();
            other[at].n = n;
            assert!(taken(other).is_none(), "{order}: {n}");
        }
        // One more of the last size, for which there is no room, or of the one
        // before it. (In one run they are as many as before.)
        for (from, to) in [(2, 4), (3, 4), (4, 3)] {
            let mut other = all.clone();
            let at = all.iter().position(|g| g.n == from).unwrap();
            other[at].n = to;
            assert_eq!(taken(other).is_none(), !stay, "{order}: {from} to {to}");
        }
    }
}

/// Without the bounded cut every group is ordered, and the rows are the same.
#[test]
fn the_cut_is_optional() {
    let (dict, store) = data(13, 40, |i| 1 + i % 3);
    let uncut = TopKOptions {
        bounded_heap: false,
        ..TopKOptions::ALL
    };
    let q =
        "SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?n LIMIT 7 OFFSET 2";
    let (full, _) = eval(&dict, &store, q, TopKOptions::NONE);
    for opts in [uncut, TopKOptions::ALL] {
        let (got, stats) = eval(&dict, &store, q, opts);
        assert_eq!((&got, stats.index_groups), (&full, 1));
    }
}

/// The objects' counters: ids in the dictionary's ranges and beyond them.
#[test]
fn an_object_table_counts_ids_beyond_its_ranges() {
    for (entities, literals) in [(10, 5), (0, 0)] {
        let mut table = ObjectTable {
            entities: vec![0; entities],
            literals: vec![0; literals],
            rest: HashMap::default(),
        };
        let ids = [
            0,
            9,
            10,
            11,
            LITERAL_FIRST_ID - 1,
            LITERAL_FIRST_ID,
            LITERAL_FIRST_ID + 4,
        ];
        let ids = ids.into_iter().chain([LITERAL_FIRST_ID + 5, u32::MAX]);
        for (i, id) in ids.clone().enumerate() {
            for _ in 0..=i {
                *table.count(id) += 1;
            }
        }
        for (i, id) in ids.enumerate() {
            assert_eq!(*table.count(id), i as u32 + 1, "{id}");
        }
        // The two outside every range, or all of them.
        assert_eq!(table.rest.len(), if entities > 0 { 5 } else { 9 });
    }
}

/// Counted from the pair list, in a table and in a map, the objects come in
/// the order they first appear in, with their smallest subject.
#[test]
fn objects_are_counted_from_the_pair_list() {
    for unused in [0, 5000] {
        let (mut dict, store) = data(29, 60, |i| 1 + i % 9);
        // More ids than the pairs are worth a table for.
        for i in 0..unused {
            dict.intern_term(&Term::iri(format!("http://ex/unused{i}")));
        }
        let p = dict.predicate_id("<http://ex/p>").unwrap();
        let mut want: Vec<(u32, u32, u32)> = Vec::new();
        for &(s, o) in store.so_by_p(p) {
            match want.iter_mut().find(|g| g.1 == o) {
                Some(g) => g.2 += 1,
                None => want.push((s, o, 1)),
            }
        }
        let ev = Evaluator::new(&dict, &store);
        let groups = ev.count_objects(p, store.so_by_p(p).len() as u64);
        assert!(groups.is_sorted_by_key(Group::position));
        let got: Vec<_> = groups.iter().map(|g| (g.first, g.key, g.n)).collect();
        assert_eq!(got, want, "{unused} unused ids");
    }
}

/// A store that counts objects without their subjects is asked for the
/// subjects at once when the variable is no key; else they are read only
/// when groups tie on every key: one by one for few groups, from the index
/// for many.
#[test]
fn smallest_subjects_are_read_when_groups_tie() {
    type Sizes = fn(usize) -> usize;
    // (sizes, ORDER BY, what the store is asked, subjects looked up)
    let cases: [(Sizes, &str, &[bool], bool); 5] = [
        (|i| 1 + i % 4, "ORDER BY ?n", &[true], false),
        (|i| 1 + i % 4, "ORDER BY (STR(?o))", &[true], false),
        // Objects of equal value: 20 pairs tie, few of 6,000 triples.
        (|_| 100, "ORDER BY ?n ?o", &[false], true),
        // And among 80 triples.
        (|i| 1 + i % 2, "ORDER BY ?o", &[false, true], false),
        // The one before the last group that fits ties with nothing.
        (|_| 100, "ORDER BY DESC(?o) LIMIT 0", &[false], false),
    ];
    for (sizes, order, asked, looked_up) in cases {
        let (dict, store) = data(401, 60, sizes);
        let store = Counters::new(store);
        let q = format!("SELECT ?o (COUNT(*) AS ?n) WHERE {{ ?s :p ?o }} GROUP BY ?o {order}");
        let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
        assert_eq!(stats.index_groups, 1);
        assert_eq!(*store.asked.borrow(), asked, "{order}");
        assert_eq!(store.lookups.get() > 0, looked_up, "{order}");
        assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{order}");
    }
}

/// A store that does not say which subject comes first, although it is asked,
/// does not change the order of the rows: groups that tie have theirs looked
/// up, and aggregates that depend on it are not taken from the sizes.
#[test]
fn smallest_subjects_may_be_withheld() {
    let _keep = KeepAll::new();
    let (dict, store) = data(401, 60, |i| 1 + (i * 5) % 7);
    for (q, sums) in [
        (
            "SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?n",
            false,
        ),
        (
            "SELECT ?n (COUNT(*) AS ?k) WHERE { { SELECT ?o (COUNT(*) AS ?n) \
             WHERE { ?s :p ?o } GROUP BY ?o } } GROUP BY ?n",
            true,
        ),
    ] {
        let full = eval(&dict, &store, q, TopKOptions::NONE).0;
        for withholds in [false, true] {
            let store = Counters {
                withholds,
                ..Counters::keeping(store.clone())
            };
            for _ in 0..2 {
                let (got, stats) = eval(&dict, &store, q, TopKOptions::ALL);
                assert_eq!(got, full, "{withholds}: {q}");
                let sums = u64::from(sums && !withholds);
                assert_eq!(stats.size_aggregates, sums, "{withholds}: {q}");
            }
        }
    }
}

/// A store that keeps the groups' sizes counts the groups for the first query
/// only, and once more for the first one that needs the smallest subjects; and
/// again whenever a query shows groups the summary does not name, as that
/// query needs them.
#[test]
fn kept_sizes_are_counted_again_only_for_what_they_do_not_know() {
    // (ORDER BY, what the store is asked, groups counted, subjects looked up)
    type Step = (&'static str, &'static [bool], u64, bool);
    // Four sizes, all named; objects of equal value have different sizes.
    let named: &[Step] = &[
        ("?n ?o", &[false], 60, false),
        ("DESC(?n) ?o LIMIT 7", &[], 0, false),
        ("?n LIMIT 7", &[true], 60, false),
        ("?n LIMIT 7", &[], 0, false),
        ("(STR(?o))", &[], 0, false),
        ("?n ?o", &[], 0, false),
    ];
    // One size of more groups than are named, in pairs of equal value.
    let many = HEAD_GROUPS as u64 + 1;
    let unnamed: &[Step] = &[
        ("?n DESC(?o) LIMIT 3", &[false], many, true),
        ("?n DESC(?o) LIMIT 3", &[false], many, true),
        ("?n LIMIT 3", &[true], many, false),
        ("?n LIMIT 3", &[true], many, false),
        ("?n DESC(?o) LIMIT 3", &[false], many, true),
    ];
    let all_ones: fn(usize) -> usize = |_| 1;
    for (objects, sizes, steps) in [
        (60, (|i| 1 + i % 4) as fn(usize) -> usize, named),
        (many as usize, all_ones, unnamed),
    ] {
        let (dict, store) = data(401, objects, sizes);
        let store = Counters::keeping(store);
        for &(order, asked, counted, looked_up) in steps {
            let q = format!(
                "SELECT ?o (COUNT(*) AS ?n) WHERE {{ ?s :p ?o }} GROUP BY ?o ORDER BY {order}"
            );
            let before = store.lookups.get();
            let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
            assert_eq!(
                (stats.index_groups, stats.counted_groups),
                (1, counted),
                "{q}"
            );
            assert_eq!(store.asked.take(), asked, "{q}");
            assert_eq!(store.lookups.get() > before, looked_up, "{q}");
            assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
        }
    }
}

/// The summary names whole sizes, the largest first, as many as fit: a query
/// that shows a group more than those has the groups counted again.
#[test]
fn the_largest_groups_are_named_up_to_a_bound() {
    for (large, limit, named) in [
        (HEAD_GROUPS, HEAD_GROUPS, true),
        (HEAD_GROUPS, HEAD_GROUPS + 1, false),
        (HEAD_GROUPS, 1, true),
        (HEAD_GROUPS + 1, 1, false),
    ] {
        let (dict, store) = data(401, large + 9, |i| if i < large { 2 } else { 1 });
        for order in ["DESC(?n)", "DESC(?n) ?o"] {
            let q = format!(
                "SELECT ?o (COUNT(?s) AS ?n) WHERE {{ ?s :p ?o }} GROUP BY ?o \
                 ORDER BY {order} LIMIT {limit}"
            );
            let full = eval(&dict, &store, &q, TopKOptions::NONE).0;
            for again in [order != "DESC(?n)", true] {
                let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
                assert_eq!(got, full, "{large}: {q}");
                assert_eq!(stats.counted_groups == 0, named && again, "{large}: {q}");
            }
        }
    }
}

/// Groups that were counted while a read failed, or until a cancel, are not
/// kept; and when the groups are counted again and the read ends early, the
/// query notices that they are not the ones summed up: it ends without a
/// panic, and the error is reported.
#[test]
fn a_read_that_ends_early_is_not_kept() {
    let many = HEAD_GROUPS + 1;
    let (dict, store) = data(401, many, |_| 1);
    let q = "SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?n LIMIT 3";
    let query = parse(&format!("{PREFIX}{q}")).unwrap();
    let full = eval(&dict, &store, q, TopKOptions::NONE).0.unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    // Whether it is the first count that ends early, or the one after it.
    for (cancelled, again) in [(false, false), (false, true), (true, false), (true, true)] {
        let store = Counters {
            cancelled: cancelled.then(|| Arc::clone(&cancel)),
            ..Counters::keeping(store.clone())
        };
        // The answer, the groups counted, and the read error.
        let ask = || {
            let scope = ReadScope::enter();
            let ev = Evaluator::new(&dict, &store).with_cancel(Arc::clone(&cancel));
            let answer = ev.evaluate(&query);
            (answer, ev.stats().counted_groups, scope.take_error())
        };
        if again {
            let (got, counted, error) = ask();
            assert_eq!(
                (got.unwrap(), counted, error),
                (full.clone(), many as u64, None)
            );
        }
        store.fails.set(true);
        let (got, _, error) = ask();
        assert!(!store.fails.get());
        if cancelled {
            assert!(matches!(got, Err(GStoreError::Cancelled)), "{got:?}");
            cancel.store(false, AtomicOrdering::SeqCst);
        } else {
            assert_eq!(error.as_deref(), Some("no such page"));
        }
        assert_eq!(store.kept.as_ref().unwrap().held().0, usize::from(again));
        for _ in 0..2 {
            let (got, counted, error) = ask();
            assert_eq!(
                (got.unwrap(), counted, error),
                (full.clone(), many as u64, None)
            );
        }
    }
}

/// A dictionary backend over an in-memory one that requests a cancel at
/// the `at`-th read, and counts the reads.
struct Tripping {
    dict: Dictionary,
    at: u64,
    reads: AtomicU64,
    cancel: Arc<AtomicBool>,
}

impl std::fmt::Debug for Tripping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tripping")
    }
}

impl DiskTermSource for Tripping {
    fn lookup(&self, space: Space, key: &str) -> Result<Option<u32>> {
        Ok(self.dict.id_of(space, key))
    }
    fn resolve(&self, space: Space, id: u32) -> Result<Option<Arc<str>>> {
        if self.reads.fetch_add(1, AtomicOrdering::SeqCst) + 1 == self.at {
            self.cancel.store(true, AtomicOrdering::SeqCst);
        }
        Ok(self.dict.resolve(space, id).map(|s| Arc::from(&*s)))
    }
    fn for_each(
        &self,
        _: Space,
        _: u32,
        _: &mut dyn FnMut(u32, &str) -> ControlFlow<()>,
    ) -> Result<()> {
        unreachable!("no query here walks the dictionary")
    }
    fn count(&self, space: Space) -> usize {
        (self.dict.id_limit(space) - space.first_id()) as usize
    }
    fn id_limit(&self, space: Space) -> u32 {
        self.dict.id_limit(space)
    }
}

/// The keys over the grouping variable poll the cancel flag as they are
/// decoded, and the query reports the cancel.
#[test]
fn decoding_the_keys_polls_the_cancel_flag() {
    let (dict, store) = data(401, 9000, |_| 1);
    let mut dict = Some(dict);
    for order in ["?o", "(STR(?o))"] {
        let cancel = Arc::new(AtomicBool::new(false));
        let tripping = Arc::new(Tripping {
            dict: dict.take().unwrap_or_else(|| data(401, 9000, |_| 1).0),
            at: 10,
            reads: AtomicU64::new(0),
            cancel: Arc::clone(&cancel),
        });
        let backed = Dictionary::from_backing(Arc::clone(&tripping) as Arc<dyn DiskTermSource>);
        let q = format!("{PREFIX}SELECT ?o WHERE {{ ?s :p ?o }} GROUP BY ?o ORDER BY {order}");
        let ev = Evaluator::new(&backed, &store).with_cancel(cancel);
        let r = ev.evaluate(&parse(&q).unwrap());
        assert!(matches!(r, Err(GStoreError::Cancelled)), "{r:?}");
        assert_eq!(ev.stats().index_groups, 1);
        let reads = tripping.reads.load(AtomicOrdering::SeqCst);
        assert!(
            (10..=POLL as u64).contains(&reads),
            "{order}: {reads} reads"
        );
    }
}

/// Every pass over the pairs, the predicates and the groups stops when the
/// flag is set, and a query that was cancelled in one reports it.
#[test]
fn the_passes_stop_when_cancelled() {
    let (dict, store) = data(401, 3000, |i| 1 + i % 3);
    let p = dict.predicate_id("<http://ex/p>").unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let ev = Evaluator::new(&dict, &store).with_cancel(Arc::clone(&cancel));
    let query = |q: &str| parse(&format!("{PREFIX}{q}")).unwrap();
    let q = query("SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?n");
    let Query::Select(select) = &q else {
        panic!("a SELECT");
    };
    let layout = VarLayout::build(&select.pattern);
    let plan = ev.lone_pattern(&select.pattern, &layout).unwrap();
    let mut gq = ev
        .group_query(select, &select.pattern, plan, &layout)
        .unwrap();
    let mut groups = ev.count_objects(p, 1 << 20);
    assert_eq!(groups.len(), 3000);
    let counts = GroupCounts::of(&groups, true, &|| false).unwrap();
    let chosen = ev.chosen_sizes(&gq, &counts, usize::MAX).unwrap();
    assert_eq!(chosen.classes, [2, 1, 0], "ascending");
    let runs: Vec<_> = (0..3).map(|i| i * 1000..(i + 1) * 1000).collect();
    let of_sizes = |groups: &[Group], runs| ev.groups_of(groups.to_vec(), &counts, &chosen, runs);
    let picked = of_sizes(&groups, &runs).unwrap();
    assert_eq!(picked.len(), 3000);

    cancel.store(true, AtomicOrdering::SeqCst);
    assert!(ev.count_objects(p, 1 << 20).is_empty());
    for grouped_by in [
        GroupedBy::Subject(p),
        GroupedBy::Object(p),
        GroupedBy::Predicate,
    ] {
        gq.grouped_by = grouped_by;
        assert!(ev.index_groups(&gq, true).unwrap().0.is_empty());
        assert!(ev.chosen_groups(&gq, usize::MAX).is_none());
    }
    assert!(ev.chosen_sizes(&gq, &counts, usize::MAX).is_none());
    let one_run: Vec<_> = std::iter::once(0..3000).collect();
    assert!(of_sizes(&groups, &runs).is_none());
    assert!(of_sizes(&groups, &one_run).is_none());
    let key = Expr::Var("n".into());
    assert!(ev.size_keys(&gq, &key, &picked, &chosen.rows).is_none());
    assert!(ev.term_keys(&gq, &groups).is_none());
    assert!(ev.of_term_keys(&gq, &key, &groups).is_none());
    assert!(ev.find_first_subjects(p, &mut groups, &one_run).is_none());
    let sols: Vec<&Binding> = chosen.rows.iter().collect();
    for func in [AggFunc::Count, AggFunc::Sum, AggFunc::Avg] {
        let of = ev.weighed_aggregate(func, Some(&key), &sols, &[1; 3], &gq.glayout);
        assert_eq!(of, None);
    }
    let over = query(&format!("SELECT (SUM(?n) AS ?t) {{ {{ {COUNTED} }} }}"));
    let Query::Select(over) = &over else {
        panic!("a SELECT");
    };
    let outer = VarLayout::build(&over.pattern);
    let r = ev.size_aggregate_rows(over, &over.pattern, &outer);
    assert!(matches!(r, Err(GStoreError::Cancelled)));
    let r = ev.index_group_rows(select, &select.pattern, &layout);
    assert!(matches!(r, Err(GStoreError::Cancelled)));
}
