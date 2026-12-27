//! Counts of subject stars from their runs (module `star_count`): which
//! queries take the rule, when it reads a predicate's list and when it looks
//! subjects up, what it does about numbers too large and about a cancel, and
//! that it leaves the plans of later queries alone. That its answers are
//! those of the evaluation is checked on every store by
//! `tests/dt_index_aggregates.rs`.

use std::cell::{Cell, RefCell};

use super::super::super::aggregate::count_items;
use super::*;
use crate::cluster::ShardedStore;
use crate::dict::Dictionary;
use crate::model::IdTriple;
use crate::parser::sparql::parse;
use crate::store::{BlocksByObject, ByObject, PairListVisitor, TripleStore};

const PREFIX: &str = "PREFIX : <http://ex/> ";

/// A store that says what its lists cost, and records which are asked for
/// and how often it is asked about one subject.
struct Priced<'c> {
    store: TripleStore,
    cost: Box<dyn Fn(PredId) -> Option<u64> + 'c>,
    /// How many triples it says a predicate has for each one that is there.
    times: u64,
    /// Called with the number of each lookup.
    on_lookup: Box<dyn Fn(u64) + 'c>,
    lists: RefCell<Vec<PredId>>,
    lookups: Cell<u64>,
    /// What it heard was spent for want of the list of a predicate.
    rent: RefCell<Vec<(PredId, u64)>>,
    /// How many keys a statistic of distinct values takes to look at.
    probes: u64,
    /// Whether it has an index of subjects, and how often one was moved.
    index: bool,
    seeks: Rc<Cell<u64>>,
    /// Whether it has the triples by object, how often a walk through them was
    /// moved, and what is called with the number of each move.
    objects: bool,
    moves: Cell<u64>,
    on_move: Box<dyn Fn(u64) + 'c>,
    /// How many of them such a walk hands out at once, if it does, how often it
    /// has (that is what is called then), and whether it keeps them.
    block: Option<usize>,
    blocks: Cell<u64>,
    keeps: bool,
    /// Whether it lends the lists that cost nothing where they are only asked
    /// for at hand.
    lends: bool,
    /// What looking a subject up costs.
    lookup: u64,
}

/// The index of [`Priced`]: a copy of the pair list, read from its end.
struct Subjects {
    pairs: Vec<(u32, u32)>,
    seeks: Rc<Cell<u64>>,
}

impl SubjectRuns for Subjects {
    fn seek(&mut self, from: u32) -> Option<(u32, u64)> {
        self.seeks.set(self.seeks.get() + 1);
        while self.pairs.last()?.0 < from {
            self.pairs.pop();
        }
        let s = self.pairs.last()?.0;
        let run = self.pairs.iter().rev().take_while(|p| p.0 == s);
        Some((s, run.count() as u64))
    }
}

/// What a step of the walk by object costs in a [`Priced`] store.
const STEP: u64 = 8;

/// The triples of a predicate of [`Priced`] by object, and the position in
/// them.
struct Objects<'a> {
    store: &'a Priced<'a>,
    triples: Vec<(u32, u32)>,
    at: usize,
}

impl ByObject for Objects<'_> {
    fn step_cost(&self) -> u64 {
        STEP
    }
    fn seek_cost(&self) -> u64 {
        LOOKUP_COST
    }
    fn seek(&mut self, from: (u32, u32)) -> Option<(u32, u32)> {
        let moves = &self.store.moves;
        moves.set(moves.get() + 1);
        if self.store.block.is_none() {
            (self.store.on_move)(moves.get());
        }
        let rest = &self.triples[self.at..];
        self.at += rest.partition_point(|&t| t < from);
        self.triples.get(self.at).copied()
    }
    fn in_blocks(&mut self) -> Option<&mut dyn BlocksByObject> {
        self.store.block.is_some().then_some(self as _)
    }
}

impl BlocksByObject for Objects<'_> {
    fn block(&mut self, from: (u32, u32), _: usize, _: &dyn Fn() -> bool) -> &[(u32, u32)] {
        self.store.blocks.set(self.store.blocks.get() + 1);
        (self.store.on_move)(self.store.blocks.get());
        self.at += self.triples[self.at..].partition_point(|&t| t < from);
        let rest = &self.triples[self.at..];
        &rest[..rest.len().min(self.store.block.unwrap())]
    }
    fn end(&mut self) -> (u64, bool) {
        (self.at as u64, self.store.keeps)
    }
}

impl<'c> Priced<'c> {
    fn new(store: TripleStore, cost: impl Fn(PredId) -> Option<u64> + 'c) -> Priced<'c> {
        Priced {
            store,
            cost: Box::new(cost),
            times: 1,
            on_lookup: Box::new(|_| ()),
            lists: RefCell::default(),
            lookups: Cell::new(0),
            rent: RefCell::default(),
            probes: 0,
            index: false,
            seeks: Rc::default(),
            objects: false,
            moves: Cell::new(0),
            on_move: Box::new(|_| ()),
            block: None,
            blocks: Cell::new(0),
            keeps: false,
            lends: false,
            lookup: LOOKUP_COST,
        }
    }

    fn looked_up(&self) {
        self.lookups.set(self.lookups.get() + 1);
        (self.on_lookup)(self.lookups.get());
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {$(
        fn $name(&self, $($arg: $t),*) -> $r {
            TripleSource::$name(&self.store, $($arg),*)
        }
    )*};
}

impl TripleSource for Priced<'_> {
    forward! {
        po_by_s(s: u32) -> Vec<(u32, u32)>;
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
    }
    fn count_so_by_p(&self, p: u32) -> u64 {
        self.times * TripleSource::count_so_by_p(&self.store, p)
    }
    fn exists(&self, s: u32, p: u32, o: u32) -> bool {
        self.looked_up();
        TripleSource::exists(&self.store, s, p, o)
    }
    fn o_by_sp(&self, s: u32, p: u32) -> Vec<u32> {
        self.looked_up();
        TripleSource::o_by_sp(&self.store, s, p)
    }
    fn count_o_by_sp(&self, s: u32, p: u32) -> u64 {
        self.looked_up();
        TripleSource::count_o_by_sp(&self.store, s, p)
    }
    fn with_so_by_p(&self, p: u32, f: &mut PairListVisitor<'_>) {
        self.lists.borrow_mut().push(p);
        TripleSource::with_so_by_p(&self.store, p, f)
    }
    fn with_pairs_at_hand(&self, p: u32, f: &mut PairListVisitor<'_>) -> bool {
        self.lends && TripleSource::with_pairs_at_hand(&self.store, p, f)
    }
    fn pair_list_cost(&self, p: u32) -> Option<u64> {
        (self.cost)(p)
    }
    fn note_lookups(&self, p: u32, cost: u64, _: &dyn Fn() -> bool) {
        self.rent.borrow_mut().push((p, cost));
    }
    fn lookup_cost(&self) -> u64 {
        self.lookup
    }
    fn distinct_stat_probes(&self, _: DistinctStat) -> u64 {
        self.probes
    }
    fn subject_runs(&self, p: u32) -> Option<Box<dyn SubjectRuns + '_>> {
        let mut pairs = TripleSource::so_by_p(&self.store, p);
        pairs.reverse();
        let seeks = Rc::clone(&self.seeks);
        self.index.then(|| Box::new(Subjects { pairs, seeks }) as _)
    }
    fn by_object(&self, p: u32) -> Option<Box<dyn ByObject + '_>> {
        let pairs = TripleSource::so_by_p(&self.store, p);
        let mut triples: Vec<(u32, u32)> = pairs.into_iter().map(|(s, o)| (o, s)).collect();
        triples.sort_unstable();
        let (store, at) = (self, 0);
        self.objects
            .then(|| Box::new(Objects { store, triples, at }) as _)
    }
}

/// Triples `:s<i> :<p> :o<j>` for every subject `i` and object `j` that
/// `of(p, i)` gives. The subjects' ids ascend with `i`.
fn data(
    subjects: usize,
    preds: &[&str],
    of: impl Fn(usize, usize) -> Range<usize>,
) -> (Dictionary, TripleStore) {
    let mut dict = Dictionary::new();
    let mut term = |name: String| dict.intern_term(&Term::iri(format!("http://ex/{name}")));
    let subs: Vec<u32> = (0..subjects).map(|i| term(format!("s{i}"))).collect();
    let objects = (0..preds.len())
        .flat_map(|p| (0..subjects).map(move |i| (p, i)))
        .map(|(p, i)| of(p, i).end)
        .max()
        .unwrap();
    let objs: Vec<u32> = (0..objects).map(|j| term(format!("o{j}"))).collect();
    let mut ids = Vec::new();
    for (p, name) in preds.iter().enumerate() {
        let pred = dict.intern_predicate(&format!("<http://ex/{name}>"));
        for (i, &s) in subs.iter().enumerate() {
            ids.extend(of(p, i).map(|j| IdTriple::new(s, pred, objs[j])));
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

/// The counts of the star in `q`, a count-only SELECT, by the rule alone.
fn counted<S: TripleSource>(ev: &Evaluator<'_, S>, q: &str) -> Option<Vec<u64>> {
    let Query::Select(q) = parse(&format!("{PREFIX}{q}")).unwrap() else {
        panic!("a SELECT: {q}");
    };
    let layout = VarLayout::build(&q.pattern);
    let items = count_items(&q, &layout).expect("only counts");
    ev.star_counts(&items, &q.pattern, &layout)
}

/// Which queries are counted from the runs: no solution is produced for
/// them; the others are evaluated as before.
#[test]
fn stars_are_counted_without_solutions() {
    let (dict, store) = data(40, &["p", "q", "r", "one"], |p, i| match p {
        0 => 0..i % 4,
        1 => i % 3..5,
        2 => 2..2 + i % 2,
        _ => i % 7..i % 7 + 1,
    });
    let taken = [
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?b }",
        "(COUNT(?a) AS ?n) (COUNT(DISTINCT ?a) AS ?m) (COUNT(DISTINCT ?c) AS ?k) { ?c :p ?a ; :q ?b }",
        "(COUNT(DISTINCT ?a) AS ?n) { ?c :p ?a ; :q ?a }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?a ; :r ?b . ?c :p ?a }",
        "(COUNT(*) AS ?n) { ?c :p :o1 ; :q ?a }",
        "(COUNT(*) AS ?n) { ?c :p :o1 ; :q :o3 }",
        "(COUNT(*) AS ?n) (COUNT(?x) AS ?m) (COUNT(DISTINCT ?x) AS ?k) { ?c :p ?a OPTIONAL { ?c :r ?x } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?c :r ?x } OPTIONAL { ?c :q ?y } }",
        // The first OPTIONAL changes no count, the second one does.
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?a :one ?x } OPTIONAL { ?c :q ?y } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?c :r ?a } OPTIONAL { ?c :q ?y } }",
        // Predicates and terms no triple has.
        "(COUNT(*) AS ?n) (COUNT(DISTINCT ?c) AS ?m) { ?c :p ?a ; :nope ?b }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q :nope }",
        "(COUNT(*) AS ?n) (COUNT(?x) AS ?m) { ?c :p ?a OPTIONAL { ?c :nope ?x } OPTIONAL { ?c :q ?y } }",
        "(COUNT(?nope) AS ?n) { ?c :p ?a ; :q ?b }",
        // Of a sub-query, too.
        "?n { { SELECT (COUNT(*) AS ?n) { ?c :p ?a ; :q ?b } } }",
    ];
    let not_taken = [
        "(COUNT(*) AS ?n) { ?c :p ?a . ?a :q ?b }",
        "(COUNT(*) AS ?n) { ?c :p ?a . ?d :q ?a }",
        "(COUNT(*) AS ?n) { ?c :p ?a . ?c :q ?c }",
        "(COUNT(*) AS ?n) { ?c :p ?a . ?c ?q ?b }",
        "(COUNT(*) AS ?n) { :s3 :p ?a . :s3 :q ?b }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?b FILTER(?a != ?b) }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?c :q ?x FILTER(?x != ?a) } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?c :q ?x ; :r ?y } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?c :q ?x } OPTIONAL { ?c :r ?x } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?x :q ?c } }",
        "(COUNT(*) AS ?n) { ?c :p ?a OPTIONAL { ?a :q ?x } }",
        "(COUNT(DISTINCT *) AS ?n) { ?c :p ?a ; :q ?b }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?b } GROUP BY ?c",
        "(SUM(?a) AS ?n) { ?c :p ?a ; :q ?b }",
    ];
    for (queries, rule) in [(&taken[..], 1), (&not_taken[..], 0)] {
        for q in queries {
            let q = format!("SELECT {q}");
            let (fast, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
            let (full, full_stats) = eval(&dict, &store, &q, TopKOptions::NONE);
            assert_eq!(fast, full, "{q}");
            assert!(fast.is_ok(), "{q}: {fast:?}");
            assert_eq!(stats.star_counts, rule, "{q}");
            if rule == 1 {
                assert_eq!((stats.bgp_bindings, stats.star_lookups), (0, 0), "{q}");
            }
            assert_eq!(full_stats.star_counts, 0, "{q}");
        }
    }
}

/// Counts of nothing but different terms do not see how often an `OPTIONAL`
/// repeats a solution, so one whose own variable is not counted is left out.
#[test]
fn an_optional_that_only_repeats_solutions_is_left_out_of_distinct_counts() {
    let (dict, store) = data(30, &["p", "q"], |p, i| if p == 0 { 0..i % 5 } else { 0..3 });
    let cases = [
        (
            "(COUNT(DISTINCT ?c) AS ?n) { ?c :p ?a OPTIONAL { ?c :q ?x } }",
            1,
        ),
        (
            "(COUNT(DISTINCT ?a) AS ?n) { ?c :p ?a OPTIONAL { ?x :q ?a } }",
            1,
        ),
        (
            "(COUNT(DISTINCT ?c) AS ?n) { { ?c :p ?a FILTER(?a != :o1) } OPTIONAL { ?a :q ?x } }",
            1,
        ),
        (
            "(COUNT(DISTINCT ?c) AS ?n) (COUNT(?c) AS ?m) { ?c :p ?a OPTIONAL { ?c :q ?x } }",
            0,
        ),
        (
            "(COUNT(DISTINCT ?x) AS ?n) { ?c :p ?a OPTIONAL { ?c :q ?x } }",
            0,
        ),
    ];
    for (q, skipped) in cases {
        let q = format!("SELECT {q}");
        let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
        assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
        assert_eq!(stats.skipped_optionals, skipped, "{q}");
    }
}

/// What a lookup costs is the store's to say. (One of a triple with a known
/// object does not depend on it.)
#[test]
fn lookups_are_weighed_at_the_stores_price() {
    const SUBJECTS: usize = 6400;
    // `:one` and `:few` of 40 subjects, `:all` of every one.
    let (dict, store) = data(SUBJECTS, &["one", "few", "all"], |p, i| match p {
        0 | 1 if i % 160 != 3 => 0..0,
        _ => 0..1,
    });
    let id = |p: &str| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
    let length = |p: PredId| store.so_by_p(p).len() as u64;
    for (lookup, star, lists, lookups) in [
        (64, ":few ?a ; :all ?b", &["few"][..], 40),
        (159, ":few ?a ; :all ?b", &["few"], 40),
        (160, ":few ?a ; :all ?b", &["few", "all"], 0),
        (160, ":few ?a ; :all ?a", &["few"], 40),
    ] {
        let mut copy = TripleStore::new();
        copy.bulk_load(store.iter_all());
        let mut priced = Priced::new(copy, |p| Some(length(p)));
        priced.lookup = lookup;
        let q = format!("SELECT (COUNT(*) AS ?n) {{ ?c {star} }}");
        let got = counted(&Evaluator::new(&dict, &priced), &q).unwrap();
        let mut copy = TripleStore::new();
        copy.bulk_load(store.iter_all());
        assert_eq!(got, counted(&Evaluator::new(&dict, &copy), &q).unwrap());
        let mut read: Vec<PredId> = priced.lists.take();
        read.sort_unstable();
        let mut want: Vec<PredId> = lists.iter().map(|p| id(p)).collect();
        want.sort_unstable();
        assert_eq!(read, want, "{star}, {lookup} a lookup: the lists read");
        assert_eq!(priced.lookups.get(), lookups, "{star}, {lookup} a lookup");
    }
}

/// Patterns that share their object are asked first unless they are much longer
/// than the shortest one: the others hear of the few subjects they leave.
#[test]
fn a_shared_object_is_asked_for_first() {
    const SUBJECTS: usize = 6300;
    // `:kind` and `:other` once each, `:a` and `:b` an object of nine and one of
    // seven: the same one for 7 subjects of 63.
    for (kinds, lists, lookups) in [
        (SUBJECTS, &["a", "b"][..], 700 + 700),
        (SUBJECTS * 4 / 5, &["a", "b"], 700 + 560),
        // Far fewer kinds: they are walked, and `:a` and `:b`, which may hear of any
        // part of them, are looked up for a quarter of their triples each before
        // they are read.
        (4158, &["a", "b", "kind", "other"], SUBJECTS / 2),
    ] {
        let (dict, store) = data(SUBJECTS, &["kind", "other", "a", "b"], |p, i| match p {
            0 if i >= kinds => 0..0,
            2 => i % 9..i % 9 + 1,
            3 => i % 7..i % 7 + 1,
            _ => 0..1,
        });
        let id = |p: &str| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
        let q = "SELECT (COUNT(DISTINCT ?k) AS ?n) (COUNT(*) AS ?m) \
                 { ?c :kind ?k ; :other ?x ; :a ?o ; :b ?o }";
        let mut copy = TripleStore::new();
        copy.bulk_load(store.iter_all());
        let priced = Priced::new(copy, |p| Some(16 * store.so_by_p(p).len() as u64));
        let got = counted(&Evaluator::new(&dict, &priced), q).unwrap();
        assert_eq!(got, [1, kinds as u64 / 9], "{kinds} kinds");
        let mut read: Vec<PredId> = priced.lists.take();
        read.sort_unstable();
        let mut want: Vec<PredId> = lists.iter().map(|p| id(p)).collect();
        want.sort_unstable();
        assert_eq!(read, want, "{kinds} kinds: the lists read");
        assert_eq!(priced.lookups.get() as usize, lookups, "{kinds} kinds");
    }
}

/// A list the store has to read is read only when the lookups would cost, or
/// have cost, as much; the shortest one, which the walk follows, always is.
#[test]
fn a_list_is_read_when_its_lookups_cost_as_much() {
    const SUBJECTS: usize = 6400;
    // `:few` of 10 subjects, `:all` and `:also` of every one, `:half` of the
    // first half, `:some` of 200 of the others, and `:rest` of the other half
    // and 10 subjects of the first one.
    let (dict, store) = data(
        SUBJECTS,
        &["few", "all", "half", "some", "also", "rest"],
        |p, i| match p {
            0 if i % 640 != 3 => 0..0,
            2 if i >= SUBJECTS / 2 => 0..0,
            3 if i < SUBJECTS / 2 || i % 16 != 0 => 0..0,
            5 if i < SUBJECTS / 2 - 10 => 0..0,
            1 => i % 9..i % 9 + 1,
            _ => 0..1,
        },
    );
    let id = |p: &str| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
    let length = |p: PredId| store.so_by_p(p).len() as u64;
    let all = SUBJECTS as u64;
    // What the lists cost, the star, the lists read, and the lookups made.
    type Cost<'c> = &'c dyn Fn(PredId) -> Option<u64>;
    let held: Cost<'_> = &|_| Some(0);
    let on_disk: Cost<'_> = &|p| Some(length(p));
    let longer: Cost<'_> = &|_| Some(LIST_LIMIT + 1);
    // Worth it for two thirds of the lookups, which comes too late.
    let late: Cost<'_> = &|p| {
        Some(if p == id("all") {
            all * LOOKUP_COST / 3
        } else {
            0
        })
    };
    let held_but_all: Cost<'_> = &|p| Some(if p == id("all") { all } else { 0 });
    let cases: [(Cost<'_>, &str, &[&str], u64); 13] = [
        (held, ":few ?a ; :all ?b", &["few", "all"], 0),
        (on_disk, ":few ?a ; :all ?b", &["few"], 10),
        (held_but_all, ":few ?a ; :all ?b", &["few"], 10),
        (on_disk, ":half ?a ; :all ?b", &["half", "all"], 0),
        // Too long together, whatever the lookups cost.
        (longer, ":few ?a ; :all ?b", &["few"], 10),
        (longer, ":half ?a ; :all ?b", &["half"], all / 2),
        // The third one is asked for no subject, for few, and for so many
        // that its lookups come to cost its list; or for too few to come to
        // cost it twice.
        (
            on_disk,
            ":some ?a ; :half ?b ; :all ?d",
            &["some", "half"],
            0,
        ),
        (on_disk, ":few ?a ; :also ?b ; :all ?d", &["few"], 20),
        (
            on_disk,
            ":half ?a ; :also ?b ; :all ?d",
            &["half", "also", "all"],
            100,
        ),
        (
            late,
            ":half ?a ; :also ?b ; :all ?d",
            &["half", "also"],
            all / 2,
        ),
        // A predicate that is there twice is read once.
        (on_disk, ":half ?a ; :all ?b ; :all ?d", &["half", "all"], 0),
        // A constant object gives as many candidates as `:rest` has subjects,
        // but `:all` hears only of the few that are both.
        (on_disk, ":half :o0 ; :rest ?a ; :all ?b", &["rest"], 10),
        // One value of a shared object after the other.
        (on_disk, ":half ?a ; :some ?a", &["half", "some"], 0),
    ];
    for (cost, star, lists, lookups) in cases {
        let priced = Priced::new(
            {
                let mut copy = TripleStore::new();
                copy.bulk_load(store.iter_all());
                copy
            },
            cost,
        );
        let q = format!("SELECT (COUNT(*) AS ?n) {{ ?c {star} }}");
        let ev = Evaluator::new(&dict, &priced);
        let got = counted(&ev, &q).unwrap();
        let mut read: Vec<PredId> = priced.lists.take();
        read.sort_unstable();
        let mut want: Vec<PredId> = lists.iter().map(|p| id(p)).collect();
        want.sort_unstable();
        assert_eq!(read, want, "{star}: the lists read");
        assert_eq!(priced.lookups.get(), lookups, "{star}: the lookups");
        let stats = ev.stats();
        assert_eq!(
            (stats.star_lists, stats.star_lookups),
            (lists.len() as u64, lookups),
            "{star}: the counters"
        );
        // The same number as without the rule.
        let plain = Evaluator::new(&dict, &store).with_topk_options(TopKOptions::NONE);
        let plain = plain.evaluate(&parse(&format!("{PREFIX}{q}")).unwrap());
        let Ok(QueryResult::Select(set)) = plain else {
            panic!("{plain:?}");
        };
        let n = set.rows[0][0].as_ref().unwrap().to_string();
        assert!(
            n.starts_with(&format!("\"{}\"", got[0])),
            "{star}: {got:?}, {n}"
        );
    }
}

/// Where the store cannot say how many subjects the first predicate has, only
/// how many triples, those are not taken for subjects: the next predicate's
/// list is read when its lookups have cost as much.
#[test]
fn a_bound_on_the_subjects_buys_no_list() {
    const SUBJECTS: usize = 6400;
    let (dict, store) = data(SUBJECTS, &["wide", "all"], |p, i| match p {
        0 if i % 640 == 3 => 0..600,
        0 => 0..0,
        _ => 0..1,
    });
    let wide = dict.predicate_id("<http://ex/wide>").unwrap();
    let q = "SELECT (COUNT(*) AS ?n) { ?c :wide ?a ; :all ?b }";
    let mut priced = Priced::new(store, |_| Some(SUBJECTS as u64));
    for probes in [0, STAT_PROBE_LIMIT + 1] {
        priced.probes = probes;
        let ev = Evaluator::new(&dict, &priced);
        assert_eq!(counted(&ev, q), Some(vec![6000]));
        assert_eq!(priced.lists.take(), [wide], "{probes} probes");
        assert_eq!(priced.lookups.take(), 10, "{probes} probes");
    }
}

/// An index of the subjects with their counts is walked where the objects do
/// not matter: neither a list nor a lookup, and few steps where the subjects
/// of two predicates lie apart. Where they do matter it is not enough.
#[test]
fn an_index_of_the_subjects_is_walked() {
    const SUBJECTS: usize = 6400;
    // Multiples of 4 below the half, subjects from the half on, and all.
    let (dict, store) = data(SUBJECTS, &["low", "high", "all"], |p, i| match p {
        0 if i >= SUBJECTS / 2 || i % 4 != 0 => 0..0,
        1 if i < SUBJECTS / 2 => 0..0,
        _ => 0..1 + i % 3,
    });
    let mut priced = Priced::new(store, |_| None);
    priced.index = true;
    let count = |pattern: &str| {
        let q = format!("SELECT (COUNT(*) AS ?n) {{ {pattern} }}");
        priced.seeks.set(0);
        let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
        assert_eq!(
            got,
            eval(&dict, &priced.store, &q, TopKOptions::NONE).0,
            "{pattern}"
        );
        assert!(priced.lists.take().is_empty(), "{pattern}");
        (stats.star_counts, stats.star_lookups, priced.seeks.get())
    };
    assert_eq!(count("?c :low ?a ; :high ?b"), (1, 0, 4));
    let (rule, lookups, seeks) = count("?c :low ?a ; :all ?b OPTIONAL { ?c :high ?d }");
    assert_eq!((rule, lookups), (1, 0));
    // Each arm once per subject, the one the walk follows twice.
    assert!(seeks <= 4 * 800 + 1, "{seeks} seeks");
    // The objects matter, and there is no list for them.
    assert_eq!(count("?c :low ?a ; :all ?a").0, 0);
    // With lists that cost something, the objects come from lookups or lists.
    priced.cost = Box::new(|p| Some(if p == 2 { LIST_LIMIT + 1 } else { 0 }));
    let q = "SELECT (COUNT(DISTINCT ?b) AS ?n) { ?c :low ?a ; :all ?b }";
    let (got, stats) = eval(&dict, &priced, q, TopKOptions::ALL);
    assert_eq!(got, eval(&dict, &priced.store, q, TopKOptions::NONE).0);
    assert_eq!((stats.star_lists, stats.star_lookups), (1, 800));
}

/// Lists for which the store names next to nothing, because their readers have
/// paid for them, are memory all the same: one count holds no more of them than
/// [`LIST_LIMIT`] is in bytes, and makes look-ups for the rest.
#[test]
fn lists_paid_for_take_their_room() {
    const SUBJECTS: usize = 1000;
    let (dict, store) = data(SUBJECTS, &["p", "q", "r", "s"], |_, _| 0..1);
    let mut priced = Priced::new(store, |_| Some(LOOKUP_COST));
    let q = "SELECT (COUNT(*) AS ?n) { ?c :p ?a ; :q ?b ; :r ?d ; :s ?e }";
    // How large a part of the limit each of them takes.
    for (part, lists) in [(100, 4), (3, 4), (2, 3), (1, 2)] {
        priced.times = LIST_LIMIT / PAIR_ROOM / SUBJECTS as u64 / part;
        let ev = Evaluator::new(&dict, &priced);
        assert_eq!(counted(&ev, q), Some(vec![SUBJECTS as u64]));
        // The first is the one that the walk follows.
        assert_eq!(priced.lists.take().len(), lists, "{part}");
        // (A few come before a list.)
        let (looked_up, rest) = (priced.lookups.take(), (4 - lists) * SUBJECTS);
        let most = rest as u64 + 10;
        assert!(
            (rest as u64..most).contains(&looked_up),
            "{part}: {looked_up}"
        );
    }
}

/// A list that turns out to be worth reading in the middle of the walk leaves
/// the walk where it is, also when the walk follows an index of the same
/// predicate: no subject is counted twice.
#[test]
fn a_list_read_in_the_middle_does_not_restart_the_walk() {
    const SUBJECTS: usize = 6400;
    let (dict, store) = data(SUBJECTS, &["p", "q"], |_, i| 0..1 + i % 2);
    let id = |p: &str| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
    // `:p` is worth reading after 100 lookups, `:q` never is.
    let mut priced = Priced::new(store, |p| {
        Some(if p == id("p") {
            100 * LOOKUP_COST
        } else {
            LIST_LIMIT + 1
        })
    });
    for index in [false, true] {
        priced.index = index;
        for pattern in [
            "?c :p ?a ; :q ?b OPTIONAL { ?c :p ?d }",
            "?c :p ?a ; :q ?b ; :p ?d",
        ] {
            let q = format!(
                "SELECT (COUNT(*) AS ?n) (COUNT(DISTINCT ?b) AS ?j) (COUNT(?d) AS ?k) \
                 (COUNT(DISTINCT ?d) AS ?l) (COUNT(DISTINCT ?c) AS ?m) {{ {pattern} }}"
            );
            let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
            let want = eval(&dict, &priced.store, &q, TopKOptions::NONE).0;
            assert_eq!(got, want, "{pattern}, index: {index}");
            assert_eq!((stats.star_counts, stats.star_lists), (1, 1), "{pattern}");
        }
    }
}

/// A list that was at hand when the star was looked at, but not any more when
/// its turn comes — a cache dropped it for the one the walk follows — is read
/// or not by what it costs then.
#[test]
fn a_list_dropped_since_is_priced_again() {
    const FEW: u64 = 160;
    let (dict, store) = data(640, &["few", "all"], |p, i| match p {
        0 if i % 4 != 0 => 0..0,
        _ => 0..2,
    });
    let [few, all] =
        ["few", "all"].map(|p| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap());
    let mut priced = Priced::new(store, |_| Some(0));
    for (later, lists, lookups) in [
        (0, &[few, all][..], 0),
        (FEW * LOOKUP_COST, &[few, all], 0),
        (FEW * LOOKUP_COST + 1, &[few], FEW),
    ] {
        let asked = Cell::new(false);
        priced.cost = Box::new(move |p| {
            let dropped = p == all && asked.replace(true);
            Some(if dropped { later } else { 0 })
        });
        let ev = Evaluator::new(&dict, &priced);
        let q = "SELECT (COUNT(*) AS ?n) { ?c :few ?a ; :all ?b }";
        assert_eq!(counted(&ev, q), Some(vec![4 * FEW]));
        assert_eq!(priced.lists.take(), lists, "costs {later}");
        assert_eq!(priced.lookups.take(), lookups, "costs {later}");
    }
}

/// The VS-tree of `store`.
fn tree_of(store: &TripleStore) -> VsTree {
    let mut entries = Vec::new();
    store.for_each_entity_adjacency(|e, outgoing, incoming| {
        let mut sig = Signature::new();
        for (edges, dir) in [(outgoing, EdgeDir::Out), (incoming, EdgeDir::In)] {
            edges.iter().for_each(|&(p, n)| sig.encode_edge(p, n, dir));
        }
        entries.push((e, sig));
    });
    VsTree::build(entries)
}

/// Where a predicate has few subjects, the VS-tree is asked for the entities
/// with every predicate, as when the star is evaluated: they may be hardly
/// any. Where every predicate has many, it is not, with the runs at hand.
#[test]
fn a_star_of_a_small_predicate_starts_from_the_tree() {
    let (dict, store) = data(40, &["even", "odd"], |p, i| 0..usize::from(i % 2 == p));
    let tree = tree_of(&store);
    for (limit, seeded) in [(20, 1), (19, 0)] {
        let _limit = vs_policy::scoped_seed_limit(limit);
        vs_policy::reset_vs_stats();
        let ev = Evaluator::with_vstree(&dict, &store, &tree).with_vs_policy(VsPolicy::Auto);
        let q = "SELECT (COUNT(*) AS ?n) { ?c :even ?a ; :odd ?b }";
        assert_eq!(counted(&ev, q), Some(vec![0]));
        let stats = vs_policy::vs_stats();
        assert_eq!((stats.seeded, stats.total()), (seeded, seeded), "{limit}");
    }
}

/// Two lists at hand are merged also where the VS-tree was asked for the entities
/// with both predicates, unless these are few.
#[test]
fn many_candidates_with_two_lists_at_hand_are_merged() {
    const SUBJECTS: usize = 3000;
    for (each, merges) in [(1, 1), (2, 1), (60, 0)] {
        // Each has half of the subjects, or somewhat more, and one in `each` both.
        let (dict, store) = data(SUBJECTS, &["p", "q"], |p, i| {
            let has = i % 2 == p || i % each == 0;
            i % (7 + p)..i % (7 + p) + 2 * usize::from(has)
        });
        let tree = tree_of(&store);
        let q = format!("SELECT {SHARED} {{ ?c :p ?a ; :q ?a }}");
        vs_policy::reset_vs_stats();
        let ev = Evaluator::with_vstree(&dict, &store, &tree).with_vs_policy(VsPolicy::Auto);
        let want = counted(&Evaluator::new(&dict, &store), &q);
        assert!(want.is_some());
        assert_eq!(counted(&ev, &q), want, "one in {each}");
        assert_eq!(vs_policy::vs_stats().seeded, 1);
        let stats = ev.stats();
        let ways = (stats.star_merges, stats.star_lists);
        assert_eq!(ways, (merges, 2 * (1 - merges)), "one in {each}");
    }
}

/// A store that says nothing about its lists, like one over shards, is not
/// asked for them: the solutions are streamed as before.
#[test]
fn shards_do_not_gather_lists_for_a_star() {
    let (dict, store) = data(300, &["p", "q"], |_, i| 0..i % 3);
    let q = "SELECT (COUNT(*) AS ?n) { ?c :p ?a ; :q ?b }";
    let want = eval(&dict, &store, q, TopKOptions::NONE).0;
    let sharded = ShardedStore::from_store(3, &store);
    let (got, stats) = eval(&dict, &sharded, q, TopKOptions::ALL);
    assert_eq!((got, stats.star_counts), (want.clone(), 0));
    let priced = Priced::new(store, |_| None);
    let (got, stats) = eval(&dict, &priced, q, TopKOptions::ALL);
    assert_eq!((got, stats.star_counts), (want, 0));
    assert!(priced.lists.borrow().is_empty());
}

/// Products beyond what a count can be are left to the evaluation (which no
/// one waits for); counts of different terms need no product.
#[test]
fn products_too_large_are_not_counted() {
    let (dict, store) = data(3, &["p", "q"], |p, i| match (p, i) {
        (0, 1) => 0..256,
        (1, 1) => 0..64,
        (1, 2) => 0..128,
        _ => 0..0,
    });
    let ev = Evaluator::new(&dict, &store);
    let star = |p: usize, q: usize| {
        let mut s = String::from("{ ?c :p ?a0");
        for i in 1..p {
            s += &format!(" ; :p ?a{i}");
        }
        for i in 0..q {
            s += &format!(" ; :q ?b{i}");
        }
        s + " }"
    };
    // 2^56 · 2^6, 2^56 · 2^12 and 2^64.
    let count = |star: &str| counted(&ev, &format!("SELECT (COUNT(*) AS ?n) {star}"));
    assert_eq!(count(&star(7, 1)), Some(vec![1 << 62]));
    assert_eq!(count(&star(7, 2)), None);
    assert_eq!(count(&star(8, 0)), None);
    let distinct = "SELECT (COUNT(DISTINCT ?a0) AS ?n) (COUNT(DISTINCT ?c) AS ?m)";
    let got = counted(&ev, &format!("{distinct} {}", star(8, 3)));
    assert_eq!(got, Some(vec![256, 1]));
    // 2^63, one more than the largest count.
    let (dict, store) = data(1, &["p", "q"], |p, _| if p == 0 { 0..256 } else { 0..128 });
    let ev = Evaluator::new(&dict, &store);
    let q = format!("SELECT (COUNT(*) AS ?n) {}", star(7, 1));
    assert_eq!(counted(&ev, &q), None);
    // More patterns than the rule takes.
    let (dict, store) = data(5, &["p"], |_, _| 0..1);
    let ev = Evaluator::new(&dict, &store);
    for (patterns, want) in [(MAX_PATTERNS, Some(vec![5])), (MAX_PATTERNS + 1, None)] {
        let q = format!("SELECT (COUNT(*) AS ?n) {}", star(patterns, 0));
        assert_eq!(counted(&ev, &q), want, "{patterns} patterns");
    }
}

/// The walk stops soon after a cancel, also while no subject matches, and
/// the query reports it.
#[test]
fn the_walk_stops_when_cancelled() {
    const SUBJECTS: usize = 20_000;
    // `:p` and `:q` share no subject; every subject has `:r`.
    let (dict, store) = data(SUBJECTS, &["p", "q", "r"], |p, i| match p {
        2 => 0..1,
        p => 0..usize::from(i % 2 == p),
    });
    let raised = |store: TripleStore, at: u64, cost: u64| {
        let cancel = Arc::new(AtomicBool::new(false));
        let raise = Arc::clone(&cancel);
        let mut priced = Priced::new(store, move |_| Some(cost));
        priced.on_lookup = Box::new(move |n| {
            if n == at {
                raise.store(true, AtomicOrdering::SeqCst);
            }
        });
        (priced, cancel)
    };
    // By lookups that find nothing, and ones that find something.
    let mut store = Some(store);
    for star in ["?c :p ?a ; :q ?b", "?c :p ?a ; :r ?b", "?c :p ?a ; :r ?a"] {
        let copy = store.take().unwrap();
        let (priced, cancel) = raised(copy, 10, LIST_LIMIT + 1);
        let q = parse(&format!("{PREFIX}SELECT (COUNT(*) AS ?n) {{ {star} }}")).unwrap();
        let ev = Evaluator::new(&dict, &priced).with_cancel(cancel);
        let r = ev.evaluate(&q);
        assert!(matches!(r, Err(GStoreError::Cancelled)), "{star}: {r:?}");
        let lookups = priced.lookups.get();
        assert!(
            (10..10 + POLL as u64).contains(&lookups),
            "{star}: {lookups}"
        );
        store = Some(priced.store);
    }
    // In lists: a cancel that is there from the start.
    let store = store.unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    let ev = Evaluator::new(&dict, &store).with_cancel(cancel);
    let q = "SELECT (COUNT(*) AS ?n) { ?c :p ?a ; :r ?b }";
    assert!(counted(&ev, q).unwrap()[0] < POLL as u64);
    // And in one subject's values.
    let (dict, store) = data(1, &["p", "q"], |p, _| p..SUBJECTS);
    let ev = Evaluator::new(&dict, &store).with_cancel(Arc::new(AtomicBool::new(true)));
    let q = "SELECT (COUNT(DISTINCT ?a) AS ?n) { ?c :p ?a ; :q ?a }";
    assert!(counted(&ev, q).unwrap()[0] <= 2 * POLL as u64);
}

/// The first BGP of its patterns decides the plan of the later ones in a
/// query, also when it was counted without a plan: the rows of a later one,
/// for which its `FILTER` alone would choose another plan, come in the order
/// they came in before.
#[test]
fn a_counted_star_leaves_the_plan_its_evaluation_would_have() {
    // `:p` comes first. A subject has fewer `:q`s than `:r`s, but `:r` is the
    // shorter list: the join with it looks smaller when only a few subjects
    // are left, those with "s99" in their names (there are more terms than a
    // substring index needs).
    let (dict, store) = data(1500, &["p", "q", "r"], |p, i| match (p, i % 15) {
        (0, 0) => i..i + 1,
        (1, _) => 0..2,
        (2, 0) => 0..20,
        _ => 0..0,
    });
    const STAR: &str = "?c :p ?a ; :q ?b ; :r ?d";
    let count = format!("SELECT (COUNT(*) AS ?n) {{ {STAR} }}");
    let few = format!("{{ {STAR} FILTER(CONTAINS(STR(?c), \"s99\")) }}");
    // The solutions of `few` at the end of the last query's, of one evaluator.
    let after = |queries: &[&str], options: TopKOptions| {
        let ev = Evaluator::new(&dict, &store).with_topk_options(options);
        let mut last = Vec::new();
        for q in queries {
            let q = parse(&format!("{PREFIX}{q}")).unwrap();
            let QueryResult::Select(set) = ev.evaluate(&q).unwrap() else {
                panic!("a SELECT");
            };
            last = set.rows;
        }
        let few = last.split_off(last.len() - 40);
        let few: Vec<_> = few.iter().map(|row| row[..4].to_vec()).collect();
        (few, ev.stats().star_counts)
    };
    let rows = format!("SELECT * {few}");
    let (alone, _) = after(&[&rows], TopKOptions::ALL);
    let (evaluated, _) = after(&[&count, &rows], TopKOptions::NONE);
    assert_ne!(alone, evaluated, "the test needs two plans to choose from");
    assert_eq!(after(&[&count, &rows], TopKOptions::ALL), (evaluated, 1));
    // In one query, whose first part only gives the variables their places.
    let first = "{ ?c :p ?a . :s0 :q ?b . :s0 :r ?d FILTER(?a = :o0) }";
    let counting = format!("SELECT * {{ {first} UNION {{ {count} }} UNION {few} }}");
    let without = format!("SELECT * {{ {first} UNION {few} }}");
    let (full, _) = after(&[&counting], TopKOptions::NONE);
    assert_ne!(
        full,
        after(&[&without], TopKOptions::NONE).0,
        "two plans here, too"
    );
    assert_eq!(after(&[&counting], TopKOptions::ALL), (full, 1));
}

/// The kinds of count there are of the triples two predicates share.
const SHARED: &str = "(COUNT(*) AS ?n) (COUNT(DISTINCT ?c) AS ?m) (COUNT(DISTINCT ?a) AS ?k)";

/// The triples two predicates share are found by merging their lists where
/// both are at hand, and the star is nothing else.
#[test]
fn two_lists_at_hand_are_merged() {
    const SUBJECTS: usize = 6000;
    let (dict, store) = data(SUBJECTS, &["p", "q", "r"], |p, i| match p {
        0 => i % 11..i % 11 + 1 + i % 4,
        1 => i % 7..i % 7 + i % 3,
        _ => 0..i % 3,
    });
    let pairs = |p: &str| {
        let p = dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
        store.so_by_p(p).len() as u64
    };
    let all = pairs("p") + pairs("q");
    let shared = [
        format!("{SHARED} {{ ?c :p ?a ; :q ?a }}"),
        "(COUNT(?a) AS ?n) (COUNT(?none) AS ?m) { ?c :q ?a . ?c :p ?a }".to_string(),
        "(COUNT(DISTINCT ?a) AS ?n) { ?c :p ?a ; :q ?a ; :p ?a }".to_string(),
        "(COUNT(DISTINCT ?c) AS ?n) { ?c :p ?a ; :q ?a }".to_string(),
    ];
    let more = [
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?a ; :r ?a }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?a ; :r ?b }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?a ; :r :o0 }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?a OPTIONAL { ?c :r ?b } }",
        "(COUNT(*) AS ?n) { ?c :p ?a ; :q ?b }",
    ];
    let queries = shared.iter().map(|q| (&q[..], 1));
    for (q, merges) in queries.chain(more.map(|q| (q, 0))) {
        let q = format!("SELECT {q}");
        let (got, stats) = eval(&dict, &store, &q, TopKOptions::ALL);
        assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
        assert_eq!((stats.star_counts, stats.star_merges), (1, merges), "{q}");
        assert_eq!((stats.star_lookups, stats.star_walks), (0, 0), "{q}");
        let steps = stats.star_merge_steps;
        assert!(
            (merges * all / 2..=merges * all).contains(&steps),
            "{q}: {steps} steps"
        );
        assert_eq!(stats.star_lists == 0, merges == 1, "{q}");
    }
    // A list that is gone when it is to be lent: the subjects are walked.
    let mut priced = Priced::new(store, |_| Some(0));
    let q = format!("SELECT {}", shared[0]);
    let ev = Evaluator::new(&dict, &priced);
    let walked = counted(&ev, &q);
    assert_eq!((ev.stats().star_merges, ev.stats().star_lists), (0, 2));
    priced.lends = true;
    let ev = Evaluator::new(&dict, &priced);
    assert_eq!(counted(&ev, &q), walked);
    assert_eq!((ev.stats().star_merges, ev.stats().star_lists), (1, 0));
    assert_eq!(priced.lists.take().len(), 2);
}

/// Where the subjects of the two lists lie in stretches of their own, a merge
/// leaps over them; and one that is cancelled ends soon, also when it finds
/// nothing.
#[test]
fn a_merge_leaps_and_can_be_cancelled() {
    const SUBJECTS: usize = 40_000;
    let steps = |stretch: usize, cancel: bool| {
        let of = |p: usize, i: usize| 0..usize::from(i / stretch % 2 == p);
        let (dict, store) = data(SUBJECTS, &["p", "q"], of);
        let ev = Evaluator::new(&dict, &store).with_cancel(Arc::new(AtomicBool::new(cancel)));
        let got = counted(&ev, &format!("SELECT {SHARED} {{ ?c :p ?a ; :q ?a }}"));
        assert_eq!(got, Some(vec![0, 0, 0]));
        assert_eq!(ev.stats().star_merges, 1);
        ev.stats().star_merge_steps
    };
    let merged = steps(1, false);
    assert!(merged > SUBJECTS as u64 * 9 / 10, "{merged} steps");
    let leapt = steps(1000, false);
    assert!(leapt * 10 <= merged, "{leapt} of {merged} steps");
    // (The first leaps, or as many steps as are made before the first look.)
    assert!(steps(1, true) <= POLL as u64);
}

/// Two predicates whose objects lie apart are at the end after a few moves in
/// the order of their objects. That is tried before their lists are read, and
/// at the start of a merge of them, for a small part of what these cost.
#[test]
fn a_walk_that_ends_at_once_is_tried_first() {
    const SUBJECTS: usize = 12_800;
    // `:low` and `:high` have no object in common, `:low` and `:some` one in
    // eight of their triples, but they have all subjects in common; `:few` are
    // merged before anything is tried.
    let (dict, store) = data(SUBJECTS, &["low", "high", "some", "few"], |p, i| match p {
        0 => i % 40..i % 40 + 1,
        1 => 50..58,
        2 => i % 5..i % 5 + 1,
        _ => i % 40..i % 40 + usize::from(i < 40),
    });
    let mut priced = Priced::new(store, |_| Some(0));
    (priced.objects, priced.lends) = (true, true);
    // The moves of the walks, and which way was taken.
    let count = |priced: &Priced<'_>, star: &str| {
        let q = format!("SELECT {SHARED} {{ ?c {star} }}");
        let (got, stats) = eval(&dict, priced, &q, TopKOptions::ALL);
        let want = eval(&dict, &priced.store, &q, TopKOptions::NONE).0;
        assert_eq!(got, want, "{star}");
        assert_eq!(stats.star_counts, 1, "{star}");
        let lists = priced.lists.take().len() as u64;
        assert_eq!(lists, stats.star_lists, "{star}");
        (
            priced.moves.take(),
            stats.star_walks,
            stats.star_merges,
            lists,
        )
    };
    // Past the first triple of `:high`, the third move, `:low` has none.
    assert_eq!(count(&priced, ":low ?a ; :high ?a"), (3, 1, 0, 0));
    // A tenth of the 25,600 pairs would pay 40 moves of 64.
    let most = PROBE_LIMIT / LOOKUP_COST;
    assert_eq!(count(&priced, ":low ?a ; :some ?a"), (most, 0, 1, 0));
    assert_eq!(count(&priced, ":few ?a ; :low ?a"), (0, 0, 1, 0));

    // With lists that are to be read, but cost less than a whole walk. (One
    // move finds a subject that both have.)
    priced.cost = Box::new(|_| Some(6400));
    assert_eq!(count(&priced, ":low ?a ; :high ?a"), (1 + 3, 1, 0, 0));
    assert_eq!(count(&priced, ":low ?a ; :some ?a"), (1 + 20, 0, 0, 2));
}

/// Inside `GRAPH`, a star is counted per graph.
#[test]
fn stars_of_named_graphs_are_counted() {
    let (mut dict, store) = data(20, &["p", "q"], |p, i| 0..(i + p) % 3);
    let mut named = BTreeMap::new();
    for g in 0..4 {
        let id = dict.intern_term(&Term::iri(format!("http://ex/g{g}")));
        let mut part = TripleStore::new();
        let kept = store.iter_all().filter(|t| t.sub % 4 >= g);
        part.bulk_load(kept.collect::<Vec<_>>());
        named.insert(id, part);
    }
    let q = "SELECT ?g ?n { GRAPH ?g { SELECT (COUNT(*) AS ?n) { ?c :p ?a ; :q ?b } } }";
    let q = parse(&format!("{PREFIX}{q}")).unwrap();
    let empty = TripleStore::new();
    let [(full, none), (got, taken)] = [TopKOptions::NONE, TopKOptions::ALL].map(|options| {
        let ev = Evaluator::new(&dict, &empty)
            .with_named(&named)
            .with_topk_options(options);
        (ev.evaluate(&q).unwrap(), ev.stats().star_counts)
    });
    assert_eq!(got, full);
    assert_eq!((none, taken), (0, 4));
}

/// Galloping finds what a search from the start finds.
#[test]
fn galloping_finds_the_first_position() {
    let list: Vec<u32> = (0..40).map(|i| i * i / 3).collect();
    for len in 0..=list.len() {
        let list = &list[..len];
        for limit in 0..560 {
            let want = list.partition_point(|&x| x < limit);
            for at in 0..=want {
                assert_eq!(
                    gallop(list, at, |&x| x < limit),
                    want,
                    "{len}, {at}, {limit}"
                );
            }
        }
    }
}

/// Leaping stops at the first subject of both lists, wherever it may start,
/// and after the steps it may take before one.
#[test]
fn leaping_finds_the_first_common_subject() {
    // Interleaved, then apart, with runs, and with 3 subjects in common.
    let list = |subjects: &mut dyn Iterator<Item = u32>| -> Vec<(u32, u32)> {
        subjects
            .flat_map(|s| (0..=s % 3).map(move |o| (s, o)))
            .collect()
    };
    let a = list(&mut (0..60).map(|i| i * 2).chain([151, 300]));
    let b = list(
        &mut [40]
            .into_iter()
            .chain((25..50).map(|i| i * 2 + 1))
            .chain(120..152),
    );
    let b = [&b[..], &[(300, 7)]].concat();
    let starts = |list: &[(u32, u32)]| -> Vec<usize> {
        let first = |&i: &usize| i == 0 || i == list.len() || list[i - 1].0 != list[i].0;
        (0..=list.len()).filter(first).collect()
    };
    let mut found = Vec::new();
    for i in starts(&a) {
        for j in starts(&b) {
            let want = a[i..]
                .iter()
                .map(|p| p.0)
                .find(|&s| b[j..].iter().any(|p| p.0 == s));
            let (mut x, mut y) = (i, j);
            let steps = leap(&a, &mut x, &b, &mut y, usize::MAX);
            let got = a.get(x).zip(b.get(y)).map(|(p, q)| (p.0, q.0));
            assert_eq!(got, want.map(|s| (s, s)), "from {i} and {j}");
            assert!(
                got.is_none() || (a[x].1, b[y].1 % 7) == (0, 0),
                "a whole run"
            );
            found.extend(want);
            // In parts of a few steps it comes to the same place.
            let (mut u, mut v, mut taken) = (i, j, 0);
            loop {
                let more = leap(&a, &mut u, &b, &mut v, 3);
                taken += more;
                assert!(more <= 3);
                if more < 3 {
                    break;
                }
            }
            assert_eq!((u, v, taken), (x, y, steps), "from {i} and {j}");
        }
    }
    found.sort_unstable();
    found.dedup();
    assert_eq!(found, [40, 151, 300]);
}

/// Patterns that have only one object in common are walked by it where no list
/// is at hand and none would be cheaper, without a list and a lookup; a few
/// triples are asked for in a long predicate, not the long one read.
#[test]
fn one_shared_object_is_walked_in_its_order() {
    const SUBJECTS: usize = 6400;
    let names = ["few", "all", "more", "none"];
    let (dict, store) = data(SUBJECTS, &names, |p, i| match p {
        0 if i % 640 == 3 => i % 7..i % 7 + 2,
        0 => 0..0,
        1 => i % 5..i % 5 + 3,
        2 => 2..4 + i % 2,
        _ => 100..101,
    });
    let of = |p: &str| {
        let id = dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
        TripleSource::count_so_by_p(&store, id)
    };
    let (few, all, more) = (of("few"), of("all"), of("more"));
    let both = "?c :all ?a ; :more ?a";
    let read = Some(20);
    // What a pair of a list costs, the pattern, whether the triples are walked
    // by object, and in how many moves at most. (One of them, and one lookup in
    // each other predicate, shows that a subject has them all.)
    let cases: &[(Option<u64>, &str, bool, u64)] = &[
        (read, both, true, 2 * all + 2),
        (Some(8), both, true, 2 * all + 2),
        // (Tried, no more: a walk may end at once.)
        (Some(7), both, false, PROBE_LIMIT / LOOKUP_COST + 1),
        (Some(0), both, false, 0),
        (None, both, false, 0),
        (read, "?c :few ?a ; :all ?a", true, 2 * few + 1),
        (read, "?c :all ?a ; :few ?a ; :more ?a", true, 3 * few + 1),
        // Nothing in common: over after the first look at each.
        (read, "?c :all ?a ; :none ?a", true, 4),
        // Not one object that all the patterns share, or something besides.
        (read, "?c :all ?a ; :more ?b", false, 0),
        (read, "?c :all ?a ; :more ?a ; :few ?b", false, 0),
        (read, "?c :all ?a ; :more ?a ; :few :o3", false, 0),
        (
            read,
            "?c :all ?a ; :more ?a OPTIONAL { ?c :few ?b }",
            false,
            0,
        ),
        (read, "?c :all ?a", false, 0),
    ];
    let mut priced = Priced::new(TripleStore::new(), |_| None);
    priced.store.bulk_load(store.iter_all());
    priced.objects = true;
    let counts = "(COUNT(*) AS ?n) (COUNT(?a) AS ?m) (COUNT(DISTINCT ?a) AS ?d) \
                  (COUNT(DISTINCT ?c) AS ?s) (COUNT(?z) AS ?z0)";
    for &(pair, pattern, walked, most) in cases {
        let priced_store = &store;
        priced.cost = Box::new(move |p| Some(pair? * priced_store.count_so_by_p(p)));
        let q = format!("SELECT {counts} WHERE {{ {pattern} }}");
        priced.moves.set(0);
        let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
        let want = eval(&dict, &store, &q, TopKOptions::NONE).0;
        assert_eq!(got, want, "{pattern}, {pair:?}");
        assert_eq!(stats.star_walks, u64::from(walked), "{pattern}, {pair:?}");
        assert!(
            priced.moves.get() <= most,
            "{pattern}: {}",
            priced.moves.get()
        );
        let rent = priced.rent.take();
        assert_eq!(stats.list_rent, rent.iter().map(|x| x.1).sum::<u64>());
        if walked {
            let (lists, lookups) = (priced.lists.take(), priced.lookups.take());
            assert!(lists.is_empty() && lookups <= 2, "{pattern}: {lists:?}");
            // The store hears what the walk cost, for each of the predicates:
            // no more than going through all its triples.
            assert_eq!(rent.len(), pattern.split(';').count(), "{pattern}");
            let moves = priced.moves.get() / rent.len() as u64;
            for (p, cost) in rent {
                let whole = 8 * TripleSource::count_so_by_p(&store, p);
                let cost_of = |moves: u64| whole.min(moves * LOOKUP_COST);
                let range = cost_of(moves.saturating_sub(1))..=cost_of(moves + 1);
                assert!(range.contains(&cost), "{pattern}: {cost}, {range:?}");
            }
        }
        priced.lists.take();
        priced.lookups.take();
    }
    // Where only the different objects are counted, the rest of an object's
    // triples is not looked at.
    priced.cost = Box::new(|_| Some(LIST_LIMIT));
    priced.moves.set(0);
    let q = "SELECT (COUNT(DISTINCT ?a) AS ?d) { ?c :all ?a ; :more ?a }";
    let (got, stats) = eval(&dict, &priced, q, TopKOptions::ALL);
    assert_eq!(got, eval(&dict, &store, q, TopKOptions::NONE).0);
    assert_eq!(stats.star_walks, 1);
    assert!(priced.moves.get() < more / 100, "{}", priced.moves.get());
}

/// Two walks that hand out many triples at once are merged, whatever their blocks
/// are; three are not, nor where one triple of an object is as good as hundreds.
/// The store hears what they cost where it has not kept what they read.
#[test]
fn two_walks_by_object_are_merged_in_blocks() {
    // (`one` and `two`: some hundred triples an object. The last ones have fewer,
    // and most of them in common.)
    let names = ["all", "more", "late", "few", "one", "two", "many", "most"];
    let (dict, store) = data(3000, &names, |p, i| match p {
        0 => i % 50..i % 50 + 3,
        1 => (7 * i) % 150..(7 * i) % 150 + 1 + i % 3,
        2 => i % 90 + 40..i % 90 + 43,
        3 if i % 20 == 9 => i % 50..i % 50 + 2,
        3 => 0..0,
        4 | 5 => i % 7..i % 7 + 1,
        _ => i % 60..i % 60 + 1 + i % p,
    });
    let mut priced = Priced::new(TripleStore::new(), |_| Some(LIST_LIMIT));
    priced.store.bulk_load(store.iter_all());
    priced.objects = true;
    let (all, solutions, objects) = (
        "(COUNT(*) AS ?n) (COUNT(DISTINCT ?a) AS ?d) (COUNT(DISTINCT ?c) AS ?s)",
        "(COUNT(*) AS ?n)",
        "(COUNT(DISTINCT ?a) AS ?d)",
    );
    let cases = [
        ("?c :all ?a ; :more ?a", true),
        ("?c :more ?a ; :late ?a", true),
        ("?c :late ?a ; :few ?a", true),
        ("?c :few ?a ; :all ?a", true),
        ("?c :many ?a ; :most ?a", true),
        ("?c :one ?a ; :two ?a", false),
        ("?c :one ?a ; :all ?a", false),
    ];
    // (Every walk is tried step by step before: it may end at once.)
    let tried = PROBE_LIMIT / LOOKUP_COST + 1;
    for block in [1, 2, 3, 10, 700, usize::MAX] {
        priced.block = Some(block);
        for (counts, (pattern, short)) in [all, solutions, objects]
            .into_iter()
            .flat_map(|counts| cases.map(|case| (counts, case)))
        {
            for keeps in [false, true] {
                priced.keeps = keeps;
                priced.moves.take();
                priced.blocks.take();
                let q = format!("SELECT {counts} {{ {pattern} }}");
                let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
                let ctx = format!("{q}, {block} at once");
                assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{ctx}");
                assert_eq!(stats.star_walks, 1, "{ctx}");
                let in_blocks = short || counts != objects;
                let moves = priced.moves.get();
                assert_eq!(priced.blocks.get() > 0, in_blocks, "{ctx}: {moves}");
                // (Small ones are left for good where little is to be merged.)
                let stays = in_blocks && block > 100;
                assert!(!stays || priced.moves.get() <= tried, "{ctx}");
                if stays || !in_blocks {
                    assert_eq!(stats.star_merge_steps > 0, in_blocks, "{ctx}");
                }
                let rent = priced.rent.take();
                if block == usize::MAX || !in_blocks || !keeps {
                    assert_eq!(rent.is_empty(), in_blocks && keeps, "{ctx}: {rent:?}");
                }
                if in_blocks && !keeps {
                    // (What it comes past, and after the blocks every step.)
                    let each = if stays { 1 } else { STEP };
                    let read = |p| 1..=TripleSource::count_so_by_p(&store, p) * each;
                    assert!(rent.iter().all(|&(p, n)| read(p).contains(&n)), "{ctx}");
                }
            }
        }
    }
    // The rest of an object that has some in common is skipped where only the
    // objects are counted.
    priced.block = Some(100);
    let steps = [solutions, objects].map(|counts| {
        let q = format!("SELECT {counts} {{ ?c :many ?a ; :most ?a }}");
        eval(&dict, &priced, &q, TopKOptions::ALL)
            .1
            .star_merge_steps
    });
    assert!(steps[1] < steps[0] / 2, "{steps:?}");
    priced.moves.take();
    priced.blocks.take();
    let q = "SELECT (COUNT(*) AS ?n) { ?c :all ?a ; :more ?a ; :few ?a }";
    let (got, _) = eval(&dict, &priced, q, TopKOptions::ALL);
    assert_eq!(got, eval(&dict, &store, q, TopKOptions::NONE).0);
    assert!(priced.moves.get() > 0 && priced.blocks.get() == 0);
}

/// Where only the objects are counted the rest of one is skipped, if a step comes
/// past many triples; it does not where others lie between those with many in
/// common, and those are merged but for a try.
#[test]
fn objects_are_skipped_where_a_step_comes_past_many_triples() {
    let (dict, store) = data(12_000, &["a", "b", "many", "most"], |p, i| {
        // Eight in common, then an object with two of each and none in common.
        let (object, within) = (i / 12 * 2, i % 12);
        match (p, within) {
            (0 | 1, 0..8) => object..object + 1,
            (0, 8..10) | (1, 10..12) => object + 1..object + 2,
            (0 | 1, _) => 0..0,
            (3, 7) => 0..0,
            _ => i / 120..i / 120 + 1,
        }
    });
    let mut priced = Priced::new(TripleStore::new(), |_| Some(LIST_LIMIT));
    priced.store.bulk_load(store.iter_all());
    priced.objects = true;
    priced.block = Some(500);
    for (pattern, skips) in [
        ("?c :a ?x ; :b ?x", false),
        ("?c :many ?x ; :most ?x", true),
    ] {
        let [all, objects] = ["*", "DISTINCT ?x"].map(|of| {
            let q = format!("SELECT (COUNT({of}) AS ?n) {{ {pattern} }}");
            let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
            assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
            assert_eq!(stats.star_walks, 1, "{q}");
            stats.star_merge_steps
        });
        assert_eq!(
            objects < all * 3 / 4,
            skips,
            "{pattern}: {objects} of {all}"
        );
    }
}

/// Two walks in blocks go on from triple to triple where next to nothing lies
/// next to what they ask for, wherever that begins, and count the same; where
/// there is something to be merged they do not.
#[test]
fn walks_with_nothing_to_be_merged_leave_the_blocks() {
    let (dict, store) = data(6000, &["thin", "thick", "late", "half"], |p, i| match p {
        0 => match i % 10 {
            0 => i..i + 1,
            _ => 0..0,
        },
        1 => i..i + 3,
        // Close together at first, then as `thin`.
        2 => match i < 1000 || i % 10 == 0 {
            true => i..i + 2,
            false => 0..0,
        },
        _ => i..i + 1 + i % 2,
    });
    let mut priced = Priced::new(TripleStore::new(), |_| Some(1 << 30));
    priced.store.bulk_load(store.iter_all());
    (priced.objects, priced.block) = (true, Some(16));
    let rounds = LONELY_ROUNDS as u64;
    for (first, blocks) in [
        ("thin", rounds..rounds + 1),
        ("late", 2 * rounds..5 * rounds),
        ("half", 300..2000),
    ] {
        for of in ["*", "DISTINCT ?a", "DISTINCT ?c"] {
            let q = format!("SELECT (COUNT({of}) AS ?n) {{ ?c :{first} ?a ; :thick ?a }}");
            priced.moves.take();
            priced.blocks.take();
            priced.rent.take();
            let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
            assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
            assert_eq!((stats.star_counts, stats.star_walks), (1, 1), "{q}");
            // (Two walks. The samples before them are not blocks.)
            let handed_out = priced.blocks.get() / 2;
            assert!(blocks.contains(&handed_out), "{q}: {handed_out} blocks");
            let moved = priced.moves.get() > SAMPLES;
            assert_eq!(moved, first != "half", "{q}: {} moves", priced.moves.get());
            // Each walk is at its end once, and the store hears of it.
            assert_eq!(priced.rent.borrow().len(), 2, "{q}");
        }
    }
}

/// Once both predicates are in memory by object the store hears no more of their
/// walk, unless a merge of the pair lists would go through a part of them only:
/// where the subjects of one lie close together. Then the longest list comes
/// first, and the other one next.
#[test]
fn a_walk_in_memory_asks_for_lists_that_are_merged_sooner() {
    let names = ["near", "wide", "rare", "spread", "beside"];
    let (dict, store) = data(4000, &names, |p, i| match p {
        0 if (1000..1100).contains(&i) => i % 17 * 40..i % 17 * 40 + 40,
        1 => i * 7 % 670..i * 7 % 670 + 6,
        2 if (1000..1100).contains(&i) => i * 7 % 670..i * 7 % 670 + 3,
        0 | 2 => 0..0,
        // (Of the same subjects as `wide`, with few triples in common.)
        4 if (1000..1100).contains(&i) => i * 7 % 670..i * 7 % 670 + 3,
        4 => i * 7 % 670 + 8..i * 7 % 670 + 11,
        _ if i % 40 == 0 => i / 40 % 17 * 40..i / 40 % 17 * 40 + 40,
        _ => 0..0,
    });
    let id = |p: &str| dict.predicate_id(&format!("<http://ex/{p}>")).unwrap();
    let of = |p: PredId| TripleSource::count_so_by_p(&store, p);
    let (near, wide) = (id("near"), id("wide"));
    let mut priced = Priced::new(TripleStore::new(), |_| None);
    priced.store.bulk_load(store.iter_all());
    (priced.objects, priced.block, priced.keeps) = (true, Some(usize::MAX), true);
    let mut rent = |first: &str, held: Option<PredId>| {
        priced.cost = Box::new(move |p| Some(if held == Some(p) { 0 } else { 1 << 30 }));
        let q = format!("SELECT (COUNT(*) AS ?n) {{ ?c :{first} ?a ; :wide ?a }}");
        let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
        assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0);
        assert_eq!(stats.star_walks, 1, "{q}");
        priced.rent.take()
    };
    let spared = rent("near", None);
    assert_eq!(spared.len(), 1);
    // (At most all that is merged by object; the subjects are a fortieth.)
    let (pred, cost) = spared[0];
    assert_eq!(pred, wide);
    assert!(cost > of(wide) / 2 && cost < of(near) + of(wide), "{cost}");
    assert_eq!(rent("near", Some(wide)), [(near, cost)]);
    // Leaps over some forty triples each take longer than ones over a few do.
    let leaps = 2 * of(id("rare"));
    let spared = rent("rare", None);
    assert!(spared.len() == 1 && spared[0].0 == wide, "{spared:?}");
    assert!(
        (13 * leaps..30 * leaps).contains(&spared[0].1),
        "{spared:?}"
    );
    assert_eq!(rent("spread", None), []);
    // The lists have the same subjects: a merge of them goes through all of both,
    // though what it finds lies close together.
    assert_eq!(rent("beside", None), []);
}

/// The store hears what the lookups in place of a list have cost, once the count
/// is made; of a list it lent it hears nothing.
#[test]
fn lookups_in_place_of_a_list_are_reported() {
    let (dict, store) = data(6400, &["few", "all"], |p, i| match p {
        0 => 0..usize::from(i % 64 == 0),
        _ => i % 5..i % 5 + 3,
    });
    let mut priced = Priced::new(store, |_| None);
    let all = dict.predicate_id("<http://ex/all>").unwrap();
    // The hundred subjects of `:few` are looked up while that costs less than
    // the list of `:all` does.
    let lookups = 100 * LOOKUP_COST;
    for (list, lists, rent) in [
        (lookups + 1, 1, vec![(all, lookups)]),
        (lookups, 2, vec![]),
        (0, 2, vec![]),
    ] {
        priced.cost = Box::new(move |p| Some(if p == all { list } else { 1 }));
        let q = "SELECT (COUNT(*) AS ?n) { ?c :few ?a ; :all ?b }";
        let (_, stats) = eval(&dict, &priced, q, TopKOptions::ALL);
        assert_eq!(priced.lists.take().len(), lists, "{list}");
        assert_eq!(stats.list_rent, rent.iter().map(|x| x.1).sum::<u64>());
        assert_eq!(priced.rent.take(), rent, "{list}");
    }
}

/// Predicates whose subjects are not the same are not walked by object, however
/// many objects they share: a few lookups show it, and the star is counted by
/// subject, from lists a store may keep. Short ones are not looked into, and
/// neither is a store where one in ten subjects has both kept from the walk.
#[test]
fn predicates_without_a_common_subject_are_not_walked_by_object() {
    const SUBJECTS: usize = 20_000;
    let names = ["even", "odd", "tenth", "one", "other"];
    let (dict, store) = data(SUBJECTS, &names, |p, i| match p {
        0 => 0..usize::from(i % 2 == 0) * 2,
        1 => 0..usize::from(i % 2 == 1) * 2,
        // Shared with `even` by one subject in ten.
        2 => 0..usize::from(i % 2 == 1 || i % 20 == 0) * 2,
        // Short, and without a common subject.
        3 => i % 90..i % 90 + usize::from(i % 100 == 0),
        _ => i % 90..i % 90 + usize::from(i % 100 == 1),
    });
    let mut priced = Priced::new(TripleStore::new(), |_| None);
    priced.store.bulk_load(store.iter_all());
    priced.objects = true;
    for (pattern, pair, walks, lookups) in [
        ("?c :even ?a ; :odd ?a", 20, 0, SAMPLES),
        ("?c :even ?a ; :tenth ?a", 20, 1, SAMPLES),
        ("?c :one ?a ; :other ?a", 20, 1, 0),
        // Where the lists cost less than a walk, none is tried either.
        ("?c :even ?a ; :odd ?a", 2, 0, SAMPLES),
        // The lists are at hand: nothing is looked into.
        ("?c :even ?a ; :odd ?a", 0, 0, 0),
    ] {
        let of = &store;
        priced.cost = Box::new(move |p| Some(pair * of.count_so_by_p(p)));
        for counted in ["*", "?a", "DISTINCT ?a", "DISTINCT ?c"] {
            let q = format!("SELECT (COUNT({counted}) AS ?n) WHERE {{ {pattern} }}");
            let (got, stats) = eval(&dict, &priced, &q, TopKOptions::ALL);
            assert_eq!(got, eval(&dict, &store, &q, TopKOptions::NONE).0, "{q}");
            assert_eq!((stats.star_counts, stats.star_walks), (1, walks), "{q}");
            assert_eq!(priced.lists.take().len(), 2 - 2 * walks as usize, "{q}");
            let asked = priced.lookups.take();
            assert!(asked <= lookups, "{q}, a pair at {pair}: {asked} lookups");
            let moves = priced.moves.take();
            assert!(walks > 0 || moves <= SAMPLES, "{q}: {moves} moves");
        }
    }
}

/// The walk by object stops soon after a cancel, whether the predicates have
/// triples in common or not.
#[test]
fn the_walk_by_object_stops_when_cancelled() {
    const SUBJECTS: usize = 20_000;
    // The same subjects and objects, in other pairs, and in the same ones.
    let (dict, store) = data(SUBJECTS, &["p", "q", "r"], |p, i| {
        let object = if p == 1 { i ^ 1 } else { i };
        object..object + 1
    });
    let mut store = Some(store);
    let stars = ["?c :p ?a ; :q ?a", "?c :p ?a ; :r ?a"];
    for (star, block) in stars.into_iter().flat_map(|s| [(s, None), (s, Some(100))]) {
        let cancel = Arc::new(AtomicBool::new(false));
        let raise = Arc::clone(&cancel);
        let mut priced = Priced::new(store.take().unwrap(), |_| Some(LIST_LIMIT));
        (priced.objects, priced.block) = (true, block);
        priced.on_move = Box::new(move |n| {
            if n == 10 {
                raise.store(true, AtomicOrdering::SeqCst);
            }
        });
        let q = parse(&format!("{PREFIX}SELECT (COUNT(*) AS ?n) {{ {star} }}")).unwrap();
        let ev = Evaluator::new(&dict, &priced).with_cancel(cancel);
        let r = ev.evaluate(&q);
        assert!(matches!(r, Err(GStoreError::Cancelled)), "{star}: {r:?}");
        let moves = priced.moves.get();
        if block.is_some() {
            assert!((10..12).contains(&priced.blocks.get()), "{star}");
            assert!(moves <= PROBE_LIMIT / LOOKUP_COST + 1, "{star}: {moves}");
        } else {
            assert!((10..10 + POLL as u64).contains(&moves), "{star}: {moves}");
        }
        drop(ev);
        store = Some(priced.store);
    }
}

/// Two predicates that are in memory by object, as far as a merge asks for them,
/// cost what the merge does, wherever they lie in the store.
#[test]
fn a_merge_in_memory_is_weighed_by_what_is_there() {
    // From an object on to another one, or to the end: a thousand triples.
    let part = |from: u32, last: u32, to_end: bool| PartByObject {
        triples: 1000,
        from: (from, 0),
        first: (from + 10, 5),
        last: (last, 5),
        to_end,
    };
    let cost = |a: PartByObject, b: PartByObject, long: u64| {
        let of = |part: PartByObject, triples: u64, list: u64| Walked {
            pred: 0,
            triples,
            list,
            step: 4,
            seek: 64,
            part: Some(part),
        };
        let preds = [
            of(a, 1000, 0),
            of(PartByObject { triples: long, ..b }, 1 << 30, 1 << 40),
        ];
        // (A lookup is dearer than what is in memory, and else than a search.)
        let pays = walk_pays(&preds, None, LOOKUP_COST);
        let merged = merged_in_memory(&preds);
        assert_eq!(pays, merged.is_some(), "{a:?}, {b:?}");
        merged
    };
    // Whole ones, a part of the second one, and one that ends before the first.
    assert_eq!(
        cost(part(0, 900, true), part(0, 900, true), 1000),
        Some(2000)
    );
    assert_eq!(
        cost(part(0, 900, true), part(10, 900, false), 3000),
        Some(4000)
    );
    assert_eq!(
        cost(part(0, 900, true), part(9, 500, true), 1000),
        Some(2000)
    );
    assert_eq!(
        cost(part(0, 900, false), part(10, 899, true), 1000),
        Some(2000)
    );
    // A long one is leapt through: two leaps for each triple of the first.
    let far = cost(part(0, 900, true), part(0, 900, true), 1 << 20).unwrap();
    assert_eq!(
        far,
        cost(part(0, 900, true), part(0, 900, true), 1 << 30).unwrap()
    );
    assert!((8_000..64_000).contains(&far), "{far}");
    // Something is missing at the start of one, or at the end.
    assert_eq!(cost(part(1, 900, true), part(1, 900, true), 1000), None);
    assert_eq!(cost(part(0, 900, true), part(11, 900, true), 1000), None);
    assert_eq!(cost(part(0, 900, true), part(0, 899, false), 1000), None);
    assert_eq!(cost(part(0, 900, false), part(0, 900, true), 1000), None);
    assert_eq!(cost(part(0, 900, false), part(0, 950, false), 1000), None);
}

/// When walking by object is worth it.
#[test]
fn a_walk_by_object_is_weighed_against_the_subjects() {
    let pays = |step: u64, seek: u64, preds: &[(u64, u64)], candidates: Option<u64>| {
        let preds: Vec<Walked> = preds
            .iter()
            .map(|&(triples, list)| Walked {
                pred: 0,
                triples,
                list,
                step,
                seek,
                part: None,
            })
            .collect();
        walk_pays(&preds, candidates, LOOKUP_COST)
    };
    // A step costs as much as a pair of the lists: a tie is a walk, cheaper
    // lists are read.
    assert!(pays(8, 64, &[(1000, 8000), (1000, 8000)], None));
    assert!(!pays(8, 64, &[(1000, 7999), (1000, 8000)], None));
    assert!(!pays(9, 64, &[(1000, 8000), (1000, 8000)], None));
    // At hand: one of the two is little help, both are all.
    assert!(!pays(8, 64, &[(1000, 0), (1000, 8000)], None));
    assert!(pays(8, 64, &[(1000, 0), (1000, 16_000)], None));
    assert!(!pays(0, 0, &[(1000, 0), (1000, 0)], None));
    // A long second one is not read by either: a search for each of the first,
    // or a lookup, whichever costs less.
    let long = (1 << 40, 1 << 43);
    assert!(pays(8, 64, &[(1000, 8000), long], None));
    assert!(!pays(8, 64, &[(1000, 7999), long], None));
    assert!(!pays(8, 65, &[(1000, 8000), long], None));
    // Few known subjects are looked up.
    assert!(!pays(8, 64, &[(1000, 8000), (1000, 8000)], Some(100)));
    assert!(pays(8, 64, &[(1000, 8000), (1000, 8000)], Some(125)));
    // Beyond every number.
    assert!(pays(8, 64, &[(u64::MAX, u64::MAX); 2], None));
    assert!(!pays(8, 64, &[], None));
}
