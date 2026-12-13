//! Data test: the work sideways information passing saves
//! (`src/query/sip.rs`), through deterministic work counters — the
//! evaluator's [`EvalStats`], the VS-tree decisions of [`vs_stats`] and a
//! store wrapper that counts index reads — never clocks. That the answers
//! stay the same is `tests/dt_sip_join.rs`'s part.
//!
//! The dataset: 1,500 films, each with a director (three films each), a
//! rating and a genre; `:d1` directs three of them.

use std::cell::Cell;

use gstore::dict::Dictionary;
use gstore::model::id::{EntityLiteralId, PredId};
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{sip_mode_on_this_thread, EvalStats, SipMode, TopKOptions};
use gstore::query::{reset_vs_stats, vs_stats, Evaluator, QueryResult, VsPolicy};
use gstore::signature::{EdgeDir, Signature, VsTree};
use gstore::store::{TripleSource, TripleStore};

const PREFIX: &str = "PREFIX : <http://ex/> ";
const FILMS: usize = 1500;

/// Counts the index reads made through it: calls and the entries they
/// return. The exact counts are forwarded to the store (they read no list).
struct Counting<'a> {
    inner: &'a TripleStore,
    calls: Cell<u64>,
    entries: Cell<u64>,
    scans: Cell<u64>,
}

impl Counting<'_> {
    fn read<T>(&self, list: Vec<T>) -> Vec<T> {
        self.calls.set(self.calls.get() + 1);
        self.entries.set(self.entries.get() + list.len() as u64);
        list
    }
}

impl TripleSource for Counting<'_> {
    fn exists(&self, s: EntityLiteralId, p: PredId, o: EntityLiteralId) -> bool {
        self.calls.set(self.calls.get() + 1);
        TripleSource::exists(self.inner, s, p, o)
    }
    fn po_by_s(&self, s: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.read(TripleSource::po_by_s(self.inner, s))
    }
    fn o_by_sp(&self, s: EntityLiteralId, p: PredId) -> Vec<EntityLiteralId> {
        self.read(TripleSource::o_by_sp(self.inner, s, p))
    }
    fn p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> Vec<PredId> {
        self.read(TripleSource::p_by_so(self.inner, s, o))
    }
    fn ps_by_o(&self, o: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.read(TripleSource::ps_by_o(self.inner, o))
    }
    fn s_by_po(&self, p: PredId, o: EntityLiteralId) -> Vec<EntityLiteralId> {
        self.read(TripleSource::s_by_po(self.inner, p, o))
    }
    fn so_by_p(&self, p: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        self.read(TripleSource::so_by_p(self.inner, p))
    }
    fn subs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        self.read(TripleSource::subs_by_p(self.inner, p))
    }
    fn objs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        self.read(TripleSource::objs_by_p(self.inner, p))
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        self.read(TripleSource::subject_keys(self.inner))
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        self.read(TripleSource::object_keys(self.inner))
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
    fn pred_card(&self, p: PredId) -> usize {
        TripleSource::pred_card(self.inner, p)
    }
    fn pred_distinct_subj(&self, p: PredId) -> usize {
        TripleSource::pred_distinct_subj(self.inner, p)
    }
    fn pred_distinct_obj(&self, p: PredId) -> usize {
        TripleSource::pred_distinct_obj(self.inner, p)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        self.scans.set(self.scans.get() + 1);
        self.read(TripleSource::iter_all(self.inner))
    }
    fn count_po_by_s(&self, s: EntityLiteralId) -> u64 {
        self.inner.count_po_by_s(s)
    }
    fn count_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> u64 {
        self.inner.count_o_by_sp(s, p)
    }
    fn count_p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> u64 {
        self.inner.count_p_by_so(s, o)
    }
    fn count_ps_by_o(&self, o: EntityLiteralId) -> u64 {
        self.inner.count_ps_by_o(o)
    }
    fn count_s_by_po(&self, p: PredId, o: EntityLiteralId) -> u64 {
        self.inner.count_s_by_po(p, o)
    }
    fn count_so_by_p(&self, p: PredId) -> u64 {
        self.inner.count_so_by_p(p)
    }
    fn distinct_p_of_s(&self, s: EntityLiteralId) -> u64 {
        self.inner.distinct_p_of_s(s)
    }
    fn distinct_p_of_o(&self, o: EntityLiteralId) -> u64 {
        self.inner.distinct_p_of_o(o)
    }
    fn has_subject(&self, s: EntityLiteralId) -> bool {
        self.inner.has_subject(s)
    }
    fn has_object(&self, o: EntityLiteralId) -> bool {
        self.inner.has_object(o)
    }
    fn has_predicate(&self, p: PredId) -> bool {
        self.inner.has_predicate(p)
    }
}

/// The films (see the module docs) and their VS-tree.
struct Films {
    dict: Dictionary,
    store: TripleStore,
    tree: VsTree,
}

/// What one evaluation did.
struct Work {
    rows: usize,
    stats: EvalStats,
    /// Index reads: calls, entries returned, whole-store scans.
    calls: u64,
    entries: u64,
    scans: u64,
}

impl Films {
    fn new() -> Films {
        let mut dict = Dictionary::new();
        let iri = |s: &str| Term::iri(format!("http://ex/{s}"));
        let pred = |dict: &mut Dictionary, s: &str| dict.intern_predicate(&iri(s).dict_key());
        let (director, rating, genre) = (
            pred(&mut dict, "director"),
            pred(&mut dict, "rating"),
            pred(&mut dict, "genre"),
        );
        let mut triples = Vec::new();
        for f in 0..FILMS {
            let film = dict.intern_term(&iri(&format!("f{f}")));
            let d = dict.intern_term(&iri(&format!("d{}", f / 3)));
            let r = dict.intern_term(&Term::plain_literal(format!("r{}", f % 10)));
            let g = dict.intern_term(&iri(&format!("G{}", f % 5)));
            triples.push(IdTriple::new(film, director, d));
            triples.push(IdTriple::new(film, rating, r));
            triples.push(IdTriple::new(film, genre, g));
        }
        let mut store = TripleStore::new();
        store.bulk_load(triples);
        let mut entries = Vec::new();
        store.for_each_entity_adjacency(|e, outgoing, incoming| {
            let mut sig = Signature::new();
            for &(p, o) in outgoing {
                sig.encode_edge(p, o, EdgeDir::Out);
            }
            for &(p, s) in incoming {
                sig.encode_edge(p, s, EdgeDir::In);
            }
            entries.push((e, sig));
        });
        Films {
            dict,
            store,
            tree: VsTree::build(entries),
        }
    }

    /// Evaluate `q` (without the VS-tree) with `options`.
    fn run(&self, q: &str, options: TopKOptions) -> Work {
        let store = Counting {
            inner: &self.store,
            calls: Cell::new(0),
            entries: Cell::new(0),
            scans: Cell::new(0),
        };
        let query = parse(&format!("{PREFIX}{q}")).unwrap();
        let ev = Evaluator::new(&self.dict, &store).with_topk_options(options);
        let rows = match ev.evaluate(&query).unwrap() {
            QueryResult::Select(rs) => rs.rows.len(),
            other => panic!("unexpected result {other:?}"),
        };
        Work {
            rows,
            stats: ev.stats(),
            calls: store.calls.get(),
            entries: store.entries.get(),
            scans: store.scans.get(),
        }
    }

    /// The VS-tree reads of evaluating `q` with the tree under
    /// [`VsPolicy::Tree`] (every subject variable consults it).
    fn tree_reads(&self, q: &str, options: TopKOptions) -> u64 {
        let query = parse(&format!("{PREFIX}{q}")).unwrap();
        let ev = Evaluator::with_vstree(&self.dict, &self.store, &self.tree)
            .with_vs_policy(VsPolicy::Tree)
            .with_topk_options(options);
        reset_vs_stats();
        ev.evaluate(&query).unwrap();
        vs_stats().tree_reads()
    }
}

#[test]
fn an_optional_right_side_is_evaluated_for_the_left_values_only() {
    let films = Films::new();
    let w = films.run(
        "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r } }",
        TopKOptions::NONE,
    );
    assert_eq!(w.rows, 3);
    // Three left solutions, each extended by its rating — not the 1,500
    // ratings of the full right side.
    assert!(w.stats.bgp_bindings < 50, "{:?}", w.stats);
    assert!(w.entries < 100, "{} entries read", w.entries);
}

#[test]
fn a_streamed_optional_looks_the_right_side_up_per_left_solution() {
    let films = Films::new();
    let w = films.run(
        "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r } } LIMIT 10",
        TopKOptions::ALL,
    );
    assert_eq!(w.rows, 3);
    assert_eq!(w.stats.streamed, 1);
    assert!(w.stats.bgp_bindings < 50, "{:?}", w.stats);
    assert!(w.entries < 100, "{} entries read", w.entries);
    // The right solutions the lookups handed out: one rating per film.
    assert_eq!(w.stats.join_probe_rows, 3, "{:?}", w.stats);
}

#[test]
fn per_row_lookups_stop_after_about_one_full_evaluation() {
    let films = Films::new();
    // Every film is a left solution: looking each one up would cost far
    // more than evaluating the 1,500 ratings once.
    let q = "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } LIMIT 100000";
    let w = films.run(q, TopKOptions::ALL);
    assert_eq!(w.rows, FILMS);
    let full = films.run(q, TopKOptions::NONE);
    assert_eq!(full.rows, FILMS);
    // The lookups stop once they cost about one evaluation of the right
    // side (`LOOKUP_COST` = 64 entries each: some 24 lookups), which then
    // runs in full.
    assert!(
        w.calls < full.calls + 100,
        "{} vs {} calls",
        w.calls,
        full.calls
    );
    assert!(
        w.stats.bgp_bindings <= full.stats.bgp_bindings + 100,
        "{:?} vs {:?}",
        w.stats,
        full.stats
    );
}

#[test]
fn per_row_lookups_are_budgeted_by_the_first_pattern_with_its_constants() {
    // 2,000 entities with a score and a kind; one of them is `:rare`. The
    // right side starts with `?e :kind :rare`: its full evaluation reads
    // one triple, so the streamed lookups must stop at once (round-2
    // review: budgeted by the predicate's 2,000 triples they went on for
    // some 30 left solutions, each a store read the full evaluation does
    // not make).
    let mut dict = Dictionary::new();
    let iri = |s: &str| Term::iri(format!("http://ex/{s}"));
    let (kind, score) = (
        dict.intern_predicate(&iri("kind").dict_key()),
        dict.intern_predicate(&iri("score").dict_key()),
    );
    let (common, rare) = (
        dict.intern_term(&iri("common")),
        dict.intern_term(&iri("rare")),
    );
    let mut triples = Vec::new();
    for e in 0..2000 {
        let id = dict.intern_term(&iri(&format!("e{e}")));
        let value = dict.intern_term(&Term::plain_literal(format!("s{}", e % 10)));
        triples.push(IdTriple::new(id, kind, if e == 7 { rare } else { common }));
        triples.push(IdTriple::new(id, score, value));
    }
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    let q = parse(&format!(
        "{PREFIX}SELECT * WHERE {{ ?e :score ?s OPTIONAL {{ ?e :kind :rare . ?e :score ?x }} }} LIMIT 100000"
    ))
    .unwrap();
    let run = |mode: SipMode| -> (usize, u64) {
        let _mode = sip_mode_on_this_thread(mode);
        let counting = Counting {
            inner: &store,
            calls: Cell::new(0),
            entries: Cell::new(0),
            scans: Cell::new(0),
        };
        let ev = Evaluator::new(&dict, &counting).with_topk_options(TopKOptions::ALL);
        let rows = match ev.evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs.rows.len(),
            other => panic!("unexpected result {other:?}"),
        };
        assert_eq!(ev.stats().streamed, 1);
        (rows, counting.calls.get())
    };
    let (rows, calls) = run(SipMode::Auto);
    let (full_rows, full_calls) = run(SipMode::Off);
    assert_eq!((rows, full_rows), (2000, 2000));
    assert!(
        calls <= full_calls + 3,
        "{calls} store reads with lookups, {full_calls} without"
    );
}

/// 2,000 entities of `:kind :common` with two scores each, every
/// `tag_every`-th of them tagged `:t`; the query looks up the kind and
/// scores of the tagged ones in a streamed OPTIONAL. Returns the rows, the
/// store reads and the work counters of a run in `mode`.
fn tagged_common_scores(
    tag_every: usize,
    mode: SipMode,
) -> (Vec<Vec<Option<String>>>, u64, EvalStats) {
    let mut dict = Dictionary::new();
    let iri = |s: &str| Term::iri(format!("http://ex/{s}"));
    let (kind, score, tag) = (
        dict.intern_predicate(&iri("kind").dict_key()),
        dict.intern_predicate(&iri("score").dict_key()),
        dict.intern_predicate(&iri("tag").dict_key()),
    );
    let (common, t) = (
        dict.intern_term(&iri("common")),
        dict.intern_term(&iri("t")),
    );
    let mut triples = Vec::new();
    for e in 0..2000 {
        let id = dict.intern_term(&iri(&format!("e{e}")));
        triples.push(IdTriple::new(id, kind, common));
        for k in 0..2 {
            let value = dict.intern_term(&Term::plain_literal(format!("s{}", (e + k) % 10)));
            triples.push(IdTriple::new(id, score, value));
        }
        if e % tag_every == 0 {
            triples.push(IdTriple::new(id, tag, t));
        }
    }
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    let q = parse(&format!(
        "{PREFIX}SELECT * WHERE {{ ?e :tag :t OPTIONAL {{ ?e :kind :common . ?e :score ?x }} }} LIMIT 100000"
    ))
    .unwrap();
    let _mode = sip_mode_on_this_thread(mode);
    let counting = Counting {
        inner: &store,
        calls: Cell::new(0),
        entries: Cell::new(0),
        scans: Cell::new(0),
    };
    let ev = Evaluator::new(&dict, &counting).with_topk_options(TopKOptions::ALL);
    let rows = match ev.evaluate(&q).unwrap() {
        QueryResult::Select(rs) => rs.rows,
        other => panic!("unexpected result {other:?}"),
    };
    assert_eq!(ev.stats().streamed, 1);
    (rows, counting.calls.get(), ev.stats())
}

#[test]
fn per_row_lookups_go_on_while_cheaper_than_the_later_steps_of_the_full_evaluation() {
    // 50 tagged entities. The right side's full evaluation reads the 2,000
    // common ones and looks up the scores of each: 50 lookups (one per
    // tagged left solution, and one more for its scores) are far cheaper,
    // and must not stop after the first pattern's 2,000 entries (round-2
    // review: budgeted by its first step alone they stopped after some 30
    // left solutions and the full evaluation ran after all).
    let (rows, calls, stats) = tagged_common_scores(40, SipMode::Auto);
    let (full_rows, full_calls, full_stats) = tagged_common_scores(40, SipMode::Off);
    assert_eq!(rows.len(), 100);
    assert_eq!(rows, full_rows);
    // Without the switch: about two reads per tagged entity, against one
    // per common entity for the full evaluation.
    assert!(
        calls * 4 < full_calls,
        "{calls} store reads with lookups, {full_calls} without"
    );
    assert!(
        stats.bgp_bindings * 4 < full_stats.bgp_bindings,
        "{stats:?} vs {full_stats:?}"
    );
}

#[test]
fn per_row_lookups_charge_every_store_lookup_they_make() {
    // Every entity is tagged: each left solution's lookup makes two store
    // lookups (its kind, then its scores), as many as the full evaluation
    // makes per entity. The lookups must stop once they have cost about one
    // full evaluation — after about half the left solutions — so the query
    // costs at most about twice the full evaluation's reads (round-2
    // review: charged one lookup each, they ran on for nearly all of them).
    // The rows after the switch come from the full evaluation, probed: the
    // same rows in the same order.
    let (rows, calls, _) = tagged_common_scores(1, SipMode::Auto);
    let (full_rows, full_calls, _) = tagged_common_scores(1, SipMode::Off);
    assert_eq!(rows.len(), 4000);
    assert_eq!(rows, full_rows);
    assert!(
        calls > full_calls,
        "the lookups should have run for a while: {calls} vs {full_calls}"
    );
    assert!(
        calls < full_calls * 2 + full_calls / 8,
        "{calls} store reads with lookups, {full_calls} without"
    );
}

#[test]
fn a_group_evaluates_a_counted_union_for_the_values_before_it() {
    let films = Films::new();
    let q = "SELECT * WHERE { ?f :director :d1 . { ?f :rating ?r } UNION { ?f :genre ?r } }";
    for options in [TopKOptions::NONE, TopKOptions::ALL] {
        let w = films.run(q, options);
        assert_eq!(w.rows, 6);
        assert!(w.stats.bgp_bindings < 50, "{:?}", w.stats);
        assert!(w.entries < 100, "{} entries read", w.entries);
    }
    // Streamed (a LIMIT): the counted conjunct is restricted to the values
    // of the one evaluated before it.
    let w = films.run(&format!("{q} LIMIT 4"), TopKOptions::ALL);
    assert_eq!(w.rows, 4);
    assert_eq!(w.stats.streamed, 1);
    assert!(w.stats.bgp_bindings < 50, "{:?}", w.stats);
}

#[test]
fn a_restricted_all_variable_pattern_reads_only_its_candidates() {
    let films = Films::new();
    for q in [
        "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f ?p ?o } }",
        "SELECT * WHERE { ?f :director :d1 . { ?f ?p ?o } }",
    ] {
        for (options, limit) in [(TopKOptions::NONE, ""), (TopKOptions::ALL, " LIMIT 50")] {
            let w = films.run(&format!("{q}{limit}"), options);
            assert_eq!(w.rows, 9, "{q}");
            // Each film's own triples — not the 4,500 of the whole store.
            assert_eq!(w.scans, 0, "{q}{limit}: the whole store was read");
            assert!(w.entries < 100, "{q}{limit}: {} entries read", w.entries);
        }
    }
}

#[test]
fn a_restricted_right_side_does_not_read_the_vs_tree() {
    let films = Films::new();
    for (options, limit) in [(TopKOptions::NONE, ""), (TopKOptions::ALL, " LIMIT 10")] {
        let left = films.tree_reads(
            &format!("SELECT * WHERE {{ ?f :director :d1 }}{limit}"),
            options,
        );
        let both = films.tree_reads(
            &format!("SELECT * WHERE {{ ?f :director :d1 OPTIONAL {{ ?f :rating ?r }} }}{limit}"),
            options,
        );
        // The right side's one pattern plans the same with or without the
        // tree's candidates, so the tree is not read for it.
        assert_eq!(both, left, "tree reads with the OPTIONAL ({limit:?})");
    }
}
