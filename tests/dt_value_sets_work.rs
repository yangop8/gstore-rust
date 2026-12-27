//! Work-counter test: value sets (`src/query/value_sets.rs`) — the values a
//! FILTER admits, found before the BGP runs and handed to its plan as
//! candidate sets — read what they save, and cost next to nothing where they
//! save nothing.
//!
//! No clocks: a store wrapper notes what is asked of the store, and
//! `EvalStats` counts the triples the scans look at (`scanned`), the BGPs
//! whose start was cut (`value_sets`), what the sets cost (`value_set_work`, in
//! entries of a list read) and the objects tested in place of the rows
//! (`values_visited`). Every query gives the same
//! rows in the same order without them. Rows on every storage layout:
//! `tests/dt_value_sets.rs`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gstore::dict::{Dictionary, DiskTermSource};
use gstore::kvstore::{DiskDict, DiskStore};
use gstore::model::id::{EntityLiteralId, PredId};
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, value_sets_on_this_thread, TopKOptions, ValueSets,
};
use gstore::query::{Evaluator, QueryResult};
use gstore::store::{IdVisitor, PairListVisitor, TripleSource, TripleStore};
use gstore::GStoreError;

const PREFIX: &str = "PREFIX : <http://ex/> ";

fn iri(local: &str) -> Term {
    Term::iri(format!("http://ex/{local}"))
}

fn lit(s: &str) -> Term {
    Term::plain_literal(s)
}

fn int(n: usize) -> Term {
    Term::typed_literal(n.to_string(), "http://www.w3.org/2001/XMLSchema#integer")
}

struct Data {
    dict: Dictionary,
    store: TripleStore,
}

impl Data {
    fn new(triples: impl IntoIterator<Item = (Term, &'static str, Term)>) -> Data {
        let mut dict = Dictionary::new();
        let ids: Vec<IdTriple> = triples
            .into_iter()
            .map(|(s, p, o)| {
                IdTriple::new(
                    dict.intern_term(&s),
                    dict.intern_predicate(&iri(p).dict_key()),
                    dict.intern_term(&o),
                )
            })
            .collect();
        let mut store = TripleStore::new();
        store.bulk_load(ids);
        Data { dict, store }
    }
}

/// What a query asked of its store.
#[derive(Debug, Default, Clone)]
struct Asked {
    /// Bounded counts, and the entries they came to together.
    counts: u64,
    counted: u64,
    /// Lists of a predicate's objects asked for, and given.
    object_lists: u64,
    object_lists_given: u64,
    /// The longest list of subjects or objects read.
    longest: u64,
    /// How often a predicate's pair list was lent.
    lent: u64,
    /// How often the objects of a subject were looked up, by predicate.
    looked_up: BTreeMap<PredId, u64>,
    /// What was paid for the pair list of a predicate that is not at hand.
    paid: BTreeMap<PredId, u64>,
    /// All calls that read a list or a count.
    calls: u64,
    /// Statistics asked for: sizes of the store and of its predicates. (A
    /// store over shards gathers lists for them.)
    statistics: u64,
}

/// The store `inner`, noting what is asked of it.
struct Probe<'a> {
    inner: &'a TripleStore,
    /// As the stores over shards: bounded counts and lists of a predicate's
    /// objects are declined.
    shards: bool,
    /// As the stores that have the pair lists at hand.
    lends: bool,
    /// As the stores that would have to read them, at any price, and that scan so
    /// many triples in the time of a look-up.
    out_of_core: Option<usize>,
    asked: RefCell<Asked>,
    /// Raised at the `trip`-th call (`0`: never).
    flag: Arc<AtomicBool>,
    trip: u64,
    calls_after: Cell<u64>,
}

impl<'a> Probe<'a> {
    fn new(inner: &'a TripleStore) -> Probe<'a> {
        Probe {
            inner,
            shards: false,
            lends: false,
            out_of_core: None,
            asked: RefCell::default(),
            flag: Arc::default(),
            trip: 0,
            calls_after: Cell::new(0),
        }
    }

    fn note(&self, f: impl FnOnce(&mut Asked)) {
        let mut asked = self.asked.borrow_mut();
        f(&mut asked);
        asked.calls += 1;
        if asked.calls == self.trip {
            self.flag.store(true, Ordering::SeqCst);
        } else if self.trip != 0 && asked.calls > self.trip {
            self.calls_after.set(self.calls_after.get() + 1);
        }
    }

    fn list(&self, ids: Vec<u32>) -> Vec<u32> {
        self.note(|a| a.longest = a.longest.max(ids.len() as u64));
        ids
    }

    fn statistic<T>(&self, n: T) -> T {
        self.asked.borrow_mut().statistics += 1;
        n
    }

    fn count(&self, n: Option<u64>) -> Option<u64> {
        self.note(|a| {
            a.counts += 1;
            a.counted += n.unwrap_or(0);
        });
        n.filter(|_| !self.shards)
    }
}

impl TripleSource for Probe<'_> {
    fn exists(&self, s: EntityLiteralId, p: PredId, o: EntityLiteralId) -> bool {
        TripleSource::exists(self.inner, s, p, o)
    }
    fn po_by_s(&self, s: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        TripleSource::po_by_s(self.inner, s)
    }
    fn o_by_sp(&self, s: EntityLiteralId, p: PredId) -> Vec<EntityLiteralId> {
        *self.asked.borrow_mut().looked_up.entry(p).or_default() += 1;
        self.list(TripleSource::o_by_sp(self.inner, s, p))
    }
    fn p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> Vec<PredId> {
        TripleSource::p_by_so(self.inner, s, o)
    }
    fn ps_by_o(&self, o: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        TripleSource::ps_by_o(self.inner, o)
    }
    fn s_by_po(&self, p: PredId, o: EntityLiteralId) -> Vec<EntityLiteralId> {
        self.list(TripleSource::s_by_po(self.inner, p, o))
    }
    fn so_by_p(&self, p: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        TripleSource::so_by_p(self.inner, p)
    }
    fn subs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        TripleSource::subs_by_p(self.inner, p)
    }
    fn objs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        TripleSource::objs_by_p(self.inner, p)
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        TripleSource::subject_keys(self.inner)
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        TripleSource::object_keys(self.inner)
    }
    fn triple_count(&self) -> u64 {
        self.statistic(TripleSource::triple_count(self.inner))
    }
    fn distinct_subjects(&self) -> usize {
        self.statistic(TripleSource::distinct_subjects(self.inner))
    }
    fn distinct_objects(&self) -> usize {
        self.statistic(TripleSource::distinct_objects(self.inner))
    }
    fn num_predicates(&self) -> usize {
        self.statistic(TripleSource::num_predicates(self.inner))
    }
    fn pred_card(&self, p: PredId) -> usize {
        self.statistic(TripleSource::pred_card(self.inner, p))
    }
    fn pred_distinct_subj(&self, p: PredId) -> usize {
        self.statistic(TripleSource::pred_distinct_subj(self.inner, p))
    }
    fn pred_distinct_obj(&self, p: PredId) -> usize {
        self.statistic(TripleSource::pred_distinct_obj(self.inner, p))
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        TripleSource::iter_all(self.inner)
    }
    fn count_s_by_po(&self, p: PredId, o: EntityLiteralId) -> u64 {
        TripleSource::count_s_by_po(self.inner, p, o)
    }
    fn count_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> u64 {
        TripleSource::count_o_by_sp(self.inner, s, p)
    }
    fn count_s_by_po_within(&self, p: PredId, o: EntityLiteralId, limit: u64) -> Option<u64> {
        self.count(self.inner.count_s_by_po_within(p, o, limit))
    }
    fn count_o_by_sp_within(&self, s: EntityLiteralId, p: PredId, limit: u64) -> Option<u64> {
        self.count(self.inner.count_o_by_sp_within(s, p, limit))
    }
    fn objs_by_p_within(&self, p: PredId, max: usize, budget: u64) -> Option<Vec<u32>> {
        let given = self
            .inner
            .objs_by_p_within(p, max, budget)
            .filter(|_| !self.shards);
        self.note(|a| {
            a.object_lists += 1;
            a.object_lists_given += u64::from(given.is_some());
        });
        given
    }
    fn with_pairs_at_hand(&self, p: PredId, f: &mut PairListVisitor<'_>) -> bool {
        if self.lends {
            self.note(|a| a.lent += 1);
        }
        self.lends && TripleSource::with_pairs_at_hand(self.inner, p, f)
    }
    fn scan_per_lookup(&self) -> usize {
        let plain = || TripleSource::scan_per_lookup(self.inner);
        self.out_of_core.unwrap_or_else(plain)
    }
    fn pair_list_cost(&self, p: PredId) -> Option<u64> {
        let pairs = TripleSource::pred_card(self.inner, p) as u64;
        self.out_of_core.map(|_| pairs * 1_000_000)
    }
    fn note_lookups(&self, p: PredId, cost: u64, _cancelled: &dyn Fn() -> bool) {
        *self.asked.borrow_mut().paid.entry(p).or_default() += cost;
    }
    fn for_each_s_by_po(
        &self,
        p: PredId,
        o: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        self.s_by_po(p, o).into_iter().try_for_each(f)
    }
}

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

/// How a query went.
struct Went {
    rows: Vec<Vec<Option<String>>>,
    scanned: u64,
    value_sets: u64,
    work: u64,
    visited: u64,
    checks: u64,
    passes: u64,
    probes: u64,
    /// Steps that took their triples from those a set was made of.
    from_sets: u64,
    asked: Asked,
}

impl Went {
    /// How often the objects of a subject under `pred` were looked up.
    fn looked_up(&self, data: &Data, pred: &str) -> u64 {
        let pred = data.dict.predicate_id(&iri(pred).dict_key()).unwrap();
        self.asked.looked_up.get(&pred).copied().unwrap_or(0)
    }

    /// What was paid for the pair list of `pred`.
    fn paid(&self, data: &Data, pred: &str) -> u64 {
        let pred = data.dict.predicate_id(&iri(pred).dict_key()).unwrap();
        self.asked.paid.get(&pred).copied().unwrap_or(0)
    }
}

/// What the store under a query is like ([`Probe`]).
#[derive(Clone, Copy, PartialEq)]
enum Like {
    /// It counts and lists, and has no pair list at hand.
    Plain,
    Shards,
    /// As a plain one, with its pair lists at hand.
    Lending,
    /// As a plain one, whose pair lists would have to be read, at any price, and
    /// that scans so many triples in the time of a look-up.
    OutOfCore(usize),
}

impl std::fmt::Debug for Went {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} rows, {} scanned, {} cut, work {}, {} visited, {} checks, {} passes, {} probes, {:?}",
            self.rows.len(),
            self.scanned,
            self.value_sets,
            self.work,
            self.visited,
            self.checks,
            self.passes,
            self.probes,
            self.asked
        )
    }
}

fn go(data: &Data, q: &str, mode: ValueSets, streaming: bool, like: Like) -> Went {
    let query = parse(&format!("{PREFIX}{q}")).unwrap();
    let _mode = value_sets_on_this_thread(mode);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    let store = Probe {
        shards: like == Like::Shards,
        lends: like == Like::Lending,
        out_of_core: match like {
            Like::OutOfCore(per_lookup) => Some(per_lookup),
            _ => None,
        },
        ..Probe::new(&data.store)
    };
    let ev = Evaluator::new(&data.dict, &store).with_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    let rows = match ev.evaluate(&query).unwrap() {
        QueryResult::Select(rs) => rs.rows,
        QueryResult::Ask(yes) => vec![vec![Some(yes.to_string())]],
        other => panic!("{other:?}"),
    };
    let stats = ev.stats();
    let asked = store.asked.borrow().clone();
    Went {
        rows,
        scanned: stats.scanned,
        value_sets: stats.value_sets,
        work: stats.value_set_work,
        visited: stats.values_visited,
        checks: stats.term_checks,
        passes: stats.value_set_passes,
        probes: stats.operand_probes,
        from_sets: stats.step_pairs,
        asked,
    }
}

/// `q` without value sets and with them (the default), by the materializing
/// evaluator and by the streaming executor, over `data`: the same rows in the
/// same order. Calls `check` with both.
fn compare(data: &Data, q: &str, check: impl Fn(&Went, &Went)) {
    for streaming in [false, true] {
        let off = go(data, q, ValueSets::Off, streaming, Like::Plain);
        let on = go(data, q, ValueSets::Auto, streaming, Like::Plain);
        assert_eq!(on.rows, off.rows, "streaming {streaming}: {q}");
        assert_eq!((off.value_sets, off.work), (0, 0), "{q}");
        let always = go(data, q, ValueSets::Always, streaming, Like::Plain);
        assert_eq!(always.rows, off.rows, "always, streaming {streaming}: {q}");
        eprintln!("{streaming} {q}\n {off:?}\n {on:?}\n {always:?}");
        check(&off, &on);
    }
}

const FILMS: usize = 20_000;

/// 20,000 films with a year (100 of them), a title each, a director out of
/// 2,000 with a name each, a kind (nineteen films in twenty have the same one
/// of twenty) and a flag (two of them); one film in ten is on a list, one in
/// a thousand on the short one. All directors are of one class.
fn films() -> Data {
    let films = (0..FILMS).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let kind = if f % 20 == 7 { f / 20 % 19 + 1 } else { 0 };
        let mut t = vec![
            (film.clone(), "year", int(1900 + f * 7 % 100)),
            (film.clone(), "title", lit(&format!("T{f}"))),
            (film.clone(), "director", iri(&format!("d{}", f % 2000))),
            (film.clone(), "kind", iri(&format!("K{kind}"))),
            (film.clone(), "flag", int(f % 2)),
        ];
        if f % 10 == 3 {
            t.push((film.clone(), "list", iri(&format!("L{f}"))));
        }
        if f % 1000 == 3 {
            t.push((film, "short", iri(&format!("L{f}"))));
        }
        t
    });
    let directors = (0..2000).flat_map(|d| {
        let director = iri(&format!("d{d}"));
        [
            (director.clone(), "name", lit(&format!("N{d}"))),
            (director, "class", iri("Director")),
        ]
    });
    Data::new(films.chain(directors))
}

#[test]
fn an_equality_starts_from_the_rows_it_keeps() {
    let data = films();
    for (q, rows) in [
        // at the start, one pattern on, and two
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?t = \"T77\") }",
            1,
        ),
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d FILTER(?d = :d12) }",
            10,
        ),
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d FILTER(sameTerm(?d, :d12)) }",
            10,
        ),
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d FILTER(?d IN (:d12, :d13)) }",
            20,
        ),
        (
            "SELECT * WHERE { ?f :director ?d . ?d :name ?n . ?f :year ?y FILTER(?n = \"N12\") }",
            10,
        ),
        // a value the store does not have
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d FILTER(?d = :nobody) }",
            0,
        ),
        // the value of a conjunct next to it
        (
            "SELECT * WHERE { ?f :director ?d . ?f :year ?y \
             FILTER(?d = :d12 && STR(?d) != \"\" && ?y != 1) }",
            10,
        ),
    ] {
        compare(&data, q, |off, on| {
            assert_eq!(on.rows.len(), rows, "{q}");
            assert!(on.scanned < 100, "{q}: {on:?}");
            assert!(off.scanned >= 1000 || rows == 0, "{q}: {off:?}");
            assert!(on.work < 4000, "{q}: {on:?}");
        });
    }
}

#[test]
fn a_range_is_tested_once_for_each_value() {
    let data = films();
    for (q, rows) in [
        (
            "SELECT * WHERE { ?f :year ?y . ?f :title ?t FILTER(?y >= 1990 && ?y < 1993) }",
            600,
        ),
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?y = 1990 || STR(?y) = \"1901\") }",
            400,
        ),
        // the narrower of two
        (
            "SELECT * WHERE { ?f :year ?y . ?f :flag ?g . ?f :title ?t FILTER(?y < 1902 && ?g > 0) }",
            200,
        ),
    ] {
        compare(&data, q, |off, on| {
            assert_eq!(on.rows.len(), rows, "{q}");
            assert_eq!(on.value_sets, 1, "{q}: {on:?}");
            assert!(on.scanned < off.scanned * 3 / 4, "{q}: {on:?} vs {off:?}");
            assert!(on.work < 50_000, "{q}: {on:?}");
        });
    }
}

/// The triples that a set was made of are all of their pattern that a solution
/// can have: the plan takes them from there, wherever the pattern stands in it,
/// and looks no subject up under that predicate.
#[test]
fn the_triples_of_a_set_are_not_looked_up_again() {
    let data = films();
    for (q, rows, preds) in [
        // The scan that the plan starts with, and the step after it.
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d . ?f :title ?t \
             FILTER(?y >= 1990 && ?y < 1993 && ?d IN (:d12, :d70, :d113, :d1056)) }",
            30,
            &["director"][..],
        ),
        // Two steps from the start.
        (
            "SELECT * WHERE { ?f :year ?y . ?f :director ?d . ?d :name ?n \
             FILTER(?n = \"N12\" || ?n = \"N13\") }",
            20,
            &["director", "name"][..],
        ),
    ] {
        compare(&data, q, |off, on| {
            assert_eq!(on.rows.len(), rows, "{q}");
            let looked_up = |went: &Went| -> Vec<u64> {
                preds.iter().map(|p| went.looked_up(&data, p)).collect()
            };
            assert_eq!(looked_up(on), vec![0; preds.len()], "{q}: {on:?}");
            assert_eq!(off.from_sets, 0, "{q}");
            assert!(on.from_sets > 0, "{q}: {on:?}");
        });
    }
}

/// Where the index is out of core, the look-ups that these triples spare are
/// worth reading some more neighbours than the plan has candidates left; not
/// where the neighbours are many times as many.
#[test]
fn triples_are_read_in_place_of_look_ups_out_of_core() {
    // Twenty films of each year, those of a few years far apart. Four in five
    // have a mark, by which the plan starts, as it has the fewest triples; two in
    // seven of these pass.
    let data = Data::new((0..20_000).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let mark = (f % 5 != 0).then(|| (film.clone(), "mark", int(f % 7)));
        [
            (film.clone(), "year", int(1000 + f * 37 % 1000)),
            (film, "title", lit(&format!("T{f}"))),
        ]
        .into_iter()
        .chain(mark)
    }));
    for (year, spared) in [
        ("?y >= 1100 && ?y < 1120", true),
        ("?y >= 1100 && ?y < 1101", false),
    ] {
        let q = format!(
            "SELECT * WHERE {{ ?f :mark ?m . ?f :year ?y . ?f :title ?t \
             FILTER({year} && ?m > 4) }}"
        );
        for streaming in [false, true] {
            let plain = go(&data, &q, ValueSets::Auto, streaming, Like::Plain);
            // For the set alone the films with such a mark are not read.
            assert!(plain.asked.longest < 1000, "{q}: {plain:?}");
            // (From 40 on the plan would scan the marks rather than look them up.)
            for per_lookup in [16, 32] {
                let like = Like::OutOfCore(per_lookup);
                let out = go(&data, &q, ValueSets::Auto, streaming, like);
                assert_eq!(out.rows, plain.rows, "{per_lookup} {q}");
                // Where a look-up is worth fewer triples of a scan, more look-ups
                // are needed to be worth the set.
                let looked_up = out.looked_up(&data, "mark");
                let read = spared && per_lookup > 16;
                assert_eq!(looked_up == 0, read, "{per_lookup} {q}: {out:?}");
                // With the list of the marks at hand neither would be done, so both
                // pay for it: else a query that is repeated would never have it.
                assert!(out.paid(&data, "mark") > 0, "{per_lookup} {q}: {out:?}");
                // (Counted or not, the marks add little to the tests of the years.)
                assert!(
                    out.work < plain.work + 50_000,
                    "{per_lookup} {q}: {out:?} vs {plain:?}"
                );
            }
        }
    }
}

/// Where a look-up is worth few triples of a scan, the set of a second value is
/// still made if it pays for itself: without it that value is looked up for every
/// candidate of the first.
#[test]
fn a_set_that_pays_is_made_where_a_look_up_is_worth_few_triples() {
    // A tenth of the films has a mark, by which the plan starts, and another tenth
    // is of a year that passes.
    let data = Data::new((0..20_000).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let mark = (f % 5 != 0).then(|| (film.clone(), "mark", int(f % 10)));
        [
            (film.clone(), "year", int(1000 + f / 10 % 40)),
            (film, "title", lit(&format!("T{f}"))),
        ]
        .into_iter()
        .chain(mark)
    }));
    let q = "SELECT * WHERE { ?f :mark ?m . ?f :year ?y . ?f :title ?t \
             FILTER(?m > 8 && ?y < 1004) }";
    for streaming in [false, true] {
        let plain = go(&data, q, ValueSets::Auto, streaming, Like::Plain);
        assert_eq!(plain.rows.len(), 200, "{plain:?}");
        for per_lookup in [4, 16, 32, 64] {
            let like = Like::OutOfCore(per_lookup);
            let out = go(&data, q, ValueSets::Auto, streaming, like);
            assert_eq!(out.rows, plain.rows, "{per_lookup}");
            let of = |pred| out.looked_up(&data, pred);
            let looked_up = [of("mark"), of("year"), of("title")];
            assert_eq!(looked_up, [0, 0, 200], "{per_lookup}: {out:?}");
        }
    }
}

/// Where a good share of the values passes, reading and sorting their subjects
/// costs more than the rows it spares: they are counted, up to that share, and
/// the plan is left as it is.
#[test]
fn a_range_that_keeps_a_good_share_is_not_read() {
    let data = films();
    for (range, share, cut) in [
        ("?y < 1905", 5, true),
        ("?y < 1908", 8, true),
        ("?y < 1930", 30, true),
        ("?y < 1950", 50, false),
        ("?y != 1930", 99, false),
    ] {
        for q in [
            format!("SELECT ?f WHERE {{ ?f :year ?y . ?f :title ?t FILTER({range}) }}"),
            format!("SELECT ?f WHERE {{ ?f :year ?y FILTER({range}) }}"),
        ] {
            compare(&data, &q, |off, on| {
                assert_eq!(on.rows.len(), FILMS * share / 100, "{q}");
                assert_eq!(on.value_sets, u64::from(cut), "{q}: {on:?}");
                if cut {
                    // (The triples of the set are looked at twice.)
                    let most = (off.scanned as usize - FILMS) + FILMS * share / 50;
                    assert!(on.scanned as usize <= most, "{q}: {on:?} vs {off:?}");
                } else {
                    assert_eq!(on.scanned, off.scanned, "{q}");
                    assert!(on.asked.longest <= 1, "{q}: {on:?}");
                    assert!(on.asked.counted <= FILMS as u64 / 2 + 1, "{q}: {on:?}");
                    assert!(on.work <= 40_000, "{q}: {on:?}");
                }
            });
            // Where a look-up is worth fewer triples of a scan, reading a
            // neighbour costs more.
            let out = go(&data, &q, ValueSets::Auto, false, Like::OutOfCore(16));
            assert_eq!(out.value_sets, u64::from(share < 10), "{q}: {out:?}");
        }
    }
}

/// The value is held by nearly every film, by half of them, or by most of
/// those with one of twenty values: its films are counted no further than
/// the plan is worth.
#[test]
fn a_value_most_subjects_have_is_counted_no_further_than_it_can_save() {
    let data = films();
    for filter in [
        "?k = :K0",
        "?k IN (:K0, :K1)",
        "?k != :K3",
        "?g = 1",
        "?g < 1",
        "?k = :K0 && ?g = 1",
    ] {
        let q = format!(
            "SELECT * WHERE {{ ?f :list ?l . ?f :kind ?k . ?f :flag ?g FILTER({filter}) }}"
        );
        compare(&data, &q, |off, on| {
            // (The start: 2,000 rows, each with a lookup, are 144,000 units: a
            // quarter may be spent on a step, and half in all. A list of more
            // than half of the predicate's triples is not read.)
            assert!(on.work <= 40_000, "{q}: {on:?}");
            assert!(on.asked.counted <= 20_002, "{q}: {on:?}");
            assert!(on.asked.longest <= 10_000, "{q}: {on:?}");
            assert!(on.scanned <= off.scanned, "{q}: {on:?} vs {off:?}");
        });
        // A plan that starts from many rows, all of which pass.
        let q = format!(
            "SELECT * WHERE {{ ?f :title ?t . ?f :kind ?k . ?f :flag ?g FILTER({filter}) }}"
        );
        compare(&data, &q, |_, on| {
            assert!(on.work <= 80_000, "{q}: {on:?}");
            assert!(on.asked.counted <= 40_000, "{q}: {on:?}");
        });
    }
}

#[test]
fn a_plan_that_starts_from_few_rows_is_left_alone() {
    let data = films();
    for q in [
        "SELECT * WHERE { :f7 :director ?d . ?d :name ?n FILTER(?n = \"N7\") }",
        "SELECT * WHERE { ?f :director :d7 . ?f :title ?t . ?f :year ?y FILTER(?t = \"T7\") }",
        "SELECT * WHERE { ?f :kind :K3 . ?f :year ?y FILTER(?y > 1950) }",
        // nothing pushed for one variable
        "SELECT * WHERE { ?f :year ?y . ?f :flag ?g FILTER(?y = ?g) }",
    ] {
        compare(&data, q, |_, on| {
            let Asked {
                counts,
                object_lists,
                ..
            } = on.asked;
            assert_eq!((on.work, counts, object_lists), (0, 0, 0), "{q}: {on:?}");
        });
    }
}

/// A reader that stops at its first rows finds them without sets as well, so
/// what they cost is bounded: for a wide range, too, that they would have to
/// be read for.
#[test]
fn an_early_stop_bounds_what_sets_may_cost() {
    let data = films();
    for (q, cuts) in [
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?y > 1901) } LIMIT 1",
            false,
        ),
        (
            "ASK { ?f :title ?t . ?f :year ?y FILTER(?y > 1901) }",
            false,
        ),
        (
            "SELECT * WHERE { ?f :title ?t . ?f :kind ?k FILTER(?k = :K0) } LIMIT 10",
            false,
        ),
        // Few rows pass: finding the first one is the work, and sets do it.
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?t = \"T19000\") } LIMIT 1",
            true,
        ),
        (
            "ASK { ?f :year ?y . ?f :director ?d FILTER(?d = :d1999) }",
            true,
        ),
    ] {
        compare(&data, q, |off, on| {
            assert_eq!(on.rows.len(), 1.max(off.rows.len()), "{q}");
            assert!(on.work <= 70_000, "{q}: {on:?}");
            if cuts {
                assert!(on.scanned < 100, "{q}: {on:?} vs {off:?}");
            }
        });
    }
}

/// Where the triples of a set cost less, as they are kept, that is no reason to
/// count those of a poor set further: a reader that may stop early would have
/// nothing left for the good one beside it. It has no fewer sets than it had, from
/// the same `LIMIT` on.
#[test]
fn a_poor_set_leaves_an_early_reader_what_a_good_one_costs() {
    // One value in ten passes, and half of the marks.
    let films = 20_000;
    let data = Data::new((0..films).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        [
            (film.clone(), "year", int(1000 + f * 37 % 10)),
            (film.clone(), "mark", int(f * 7919 % films * 60 / films)),
            (film, "title", lit(&format!("T{f}"))),
        ]
    }));
    let q = |limit: usize| {
        format!(
            "SELECT * WHERE {{ ?f :year ?y . ?f :mark ?m . ?f :title ?t \
             FILTER(?y >= 1003 && ?y < 1004 && ?m >= 30) }} LIMIT {limit}"
        )
    };
    let sets = |limit: usize, like: Like| {
        let on = go(&data, &q(limit), ValueSets::Auto, true, like);
        let off = go(&data, &q(limit), ValueSets::Off, true, like);
        assert_eq!(on.rows, off.rows, "LIMIT {limit}");
        // (Of the rows before the last one wanted, one in ten is read.)
        assert!(on.value_sets == 0 || on.scanned < off.scanned / 2, "{on:?}");
        on.value_sets
    };
    // The store has listed the values of both for a reader of all solutions.
    for filter in [
        "?f :year ?y FILTER(?y > 1008)",
        "?f :mark ?m FILTER(?m > 58)",
    ] {
        let all = format!("SELECT * WHERE {{ {filter} }}");
        go(&data, &all, ValueSets::Auto, true, Like::Plain);
    }
    // (In the first store the triples of the marks cost most, in the last one
    // least.)
    let mut made = [0; 3];
    for limit in (200..560).step_by(5) {
        let likes = [Like::OutOfCore(16), Like::OutOfCore(32), Like::Plain];
        let now = likes.map(|like| sets(limit, like));
        assert!(
            now[0] <= now[1] && now[1] <= now[2],
            "LIMIT {limit}: {now:?}"
        );
        for (made, now) in made.iter_mut().zip(now) {
            *made += now;
        }
    }
    assert!(0 < made[0] && made[0] < 72, "{made:?}");
}

/// `EXISTS` is asked for each solution: all its probes share one bound, and a
/// FILTER whose sets did not help is not tried again.
#[test]
fn the_probes_of_an_exists_share_one_bound() {
    let data = films();
    // (`?x` is not bound outside: every probe starts from all titles.)
    let q = |inner: &str, outer: &str| {
        format!("SELECT ?l WHERE {{ ?f :{outer} ?l FILTER EXISTS {{ {inner} FILTER(?x != ?f) }} }}")
    };
    // Sets that cut nothing: one attempt, however many probes.
    let none = "?x :title ?t . ?x :kind ?k FILTER(?k = :K0)";
    let work = |inner: &str, outer: &str| {
        let q = q(inner, outer);
        let off = go(&data, &q, ValueSets::Off, true, Like::Plain);
        let on = go(&data, &q, ValueSets::Auto, true, Like::Plain);
        eprintln!("{q}\n {off:?}\n {on:?}");
        assert_eq!(on.rows, off.rows, "{q}");
        (on.rows.len(), on.work, on.asked)
    };
    let (few, once, _) = work(none, "short");
    let (many, all, _) = work(none, "list");
    assert!(many == 2000 && few == 20, "{few} and {many} probes");
    assert!(all <= once.max(1) * 2, "{once} for {few}, {all} for {many}");
    // Sets that help: all of them within the bound.
    let some = "?x :title ?t . ?x :director ?d FILTER(?d = :d999)";
    let (_, all, asked) = work(some, "list");
    assert!((10_000..70_000).contains(&all), "{all}: {asked:?}");
}

/// A statistic can cost a store over shards a list from each of them, so the
/// number asked for does not depend on the number of rows: not where a
/// pattern is looked up for each row and its other end has candidates, and
/// not in the probes of an `EXISTS` whose FILTER no value set can use.
#[test]
fn statistics_are_not_asked_for_each_row() {
    let data = films();
    let asked = |q: &str, streaming: bool| {
        let off = go(&data, q, ValueSets::Off, streaming, Like::Shards);
        let on = go(&data, q, ValueSets::Auto, streaming, Like::Shards);
        assert_eq!(on.rows, off.rows, "{q}");
        eprintln!("{streaming} {q}\n {off:?}\n {on:?}");
        (on.rows.len(), off.asked.statistics, on.asked.statistics)
    };
    for streaming in [false, true] {
        // Every director is a candidate, from the pattern of the class.
        for tail in [
            "?f :director ?d . ?d :class :Director",
            "?f :director ?d . ?d :class :Director . ?d :name ?n",
        ] {
            let q = |start: &str| format!("SELECT ?f WHERE {{ ?f :{start} ?x . {tail} }}");
            let (few, _, at_few) = asked(&q("short"), streaming);
            let (many, _, at_many) = asked(&q("list"), streaming);
            assert_eq!((few, many), (20, 2000), "{tail}");
            assert!(at_many <= at_few + 20, "{at_few}, then {at_many}: {tail}");
        }
        let q = "SELECT ?f WHERE { ?f :list ?l \
                 FILTER EXISTS { ?f :year ?y . ?f :flag ?g FILTER(?y != ?g) } }";
        let (rows, off, on) = asked(q, streaming);
        assert_eq!(rows, 2000, "{q}");
        assert_eq!(on, off, "{q}");
    }
}

/// Stores over shards gather a whole list for a count: there nothing is
/// weighed twice, no list of objects is read, and only an equality with one
/// value cuts the pattern the plan starts with.
#[test]
fn stores_over_shards_weigh_nothing() {
    let data = films();
    for (q, cut) in [
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?t = \"T77\") }",
            true,
        ),
        (
            "SELECT * WHERE { ?f :title ?t . ?f :year ?y FILTER(?t IN (\"T77\", \"T78\")) }",
            false,
        ),
        (
            "SELECT * WHERE { ?f :year ?y . ?f :title ?t FILTER(?y >= 1990 && ?y < 1993) }",
            false,
        ),
        (
            "SELECT * WHERE { ?f :title ?t . ?f :kind ?k FILTER(?k = :K0) }",
            false,
        ),
    ] {
        for streaming in [false, true] {
            let off = go(&data, q, ValueSets::Off, streaming, Like::Shards);
            let on = go(&data, q, ValueSets::Auto, streaming, Like::Shards);
            assert_eq!(on.rows, off.rows, "{q}");
            assert_eq!(on.asked.object_lists_given, 0, "{q}: {on:?}");
            assert!(on.asked.counts <= 2, "{q}: {on:?}");
            assert!(on.work < 1000, "{q}: {on:?}");
            if cut {
                assert!(on.scanned < 100, "{q}: {on:?}");
            }
            let always = go(&data, q, ValueSets::Always, streaming, Like::Shards);
            assert_eq!(always.rows, off.rows, "{q}");
        }
    }
}

/// Where the pair lists are at hand, the subjects of many values are found in
/// one pass over a list, without a count or a list for each value; the ones of
/// a few values are counted and read as before. A pass that finds more than
/// half of the triples ends, and nothing is looked up instead.
#[test]
fn many_values_are_found_in_one_pass() {
    // 20,000 films of 300 makers; the first 200 of them have made a third.
    let data = Data::new((0..FILMS).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let maker = if f % 3 == 0 {
            f / 3 % 200
        } else {
            200 + f % 100
        };
        [
            (film.clone(), "maker", lit(&format!("{maker:03}"))),
            (film, "title", lit(&format!("T{f}"))),
        ]
    }));
    // Whether the start is cut, the passes, and the counts asked for.
    for (test, cut, passes, counts) in [
        ("?m < \"200\"", 1, 1, 0),
        ("?m > \"005\"", 0, 1, 0),
        ("?m < \"010\"", 1, 0, 10),
    ] {
        let q = format!("SELECT * WHERE {{ ?f :maker ?m . ?f :title ?t FILTER({test}) }}");
        for streaming in [false, true] {
            let off = go(&data, &q, ValueSets::Off, streaming, Like::Lending);
            let on = go(&data, &q, ValueSets::Auto, streaming, Like::Lending);
            assert!(on.rows == off.rows && !on.rows.is_empty(), "{q}");
            let went = (on.value_sets, on.passes, on.asked.counts);
            assert_eq!(went, (cut, passes, counts), "{q}: {on:?}");
            // (The scan of the films reads no list of a maker's, either; the
            // step after it looks titles up.)
            assert!(passes == 0 || on.asked.longest <= 1, "{q}: {on:?}");
            let plain = go(&data, &q, ValueSets::Auto, streaming, Like::Plain);
            assert!(plain.rows == off.rows && plain.passes == 0, "{q}");
            assert!(
                passes > 0 || on.work == plain.work,
                "{q}: {on:?} vs {plain:?}"
            );
            let always = go(&data, &q, ValueSets::Always, streaming, Like::Lending);
            assert!(always.rows == off.rows, "{q}");
        }
    }
}

/// A pass that would search for the object of every pair is not made: the ids of
/// entities and literals lie too far apart for a bitmap. The set is given up, as
/// it is where no list is at hand.
#[test]
fn entities_and_literals_are_not_found_in_a_pass() {
    // 20,000 films with 600 makers, as many of them literals as not.
    let data = Data::new((0..FILMS).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let maker = f * 7 % 600;
        let name = format!("{maker:03}");
        let maker = if maker % 2 == 0 {
            lit(&name)
        } else {
            iri(&name)
        };
        [
            (film.clone(), "maker", maker),
            (film, "title", lit(&format!("T{f}"))),
        ]
    }));
    let end = "?f :title ?t FILTER(REGEX(STR(?m), \"[0-9][0-3][0-9]$\")";
    // All of the objects, and the literals or the entities among them.
    for (and, passes) in [("", 0), (" && isLITERAL(?m)", 1), (" && isIRI(?m)", 1)] {
        let q = format!("SELECT * WHERE {{ ?f :maker ?m . {end}{and}) }}");
        for streaming in [false, true] {
            let off = go(&data, &q, ValueSets::Off, streaming, Like::Lending);
            let on = go(&data, &q, ValueSets::Auto, streaming, Like::Lending);
            assert!(on.rows == off.rows && !on.rows.is_empty(), "{q}");
            assert_eq!(on.passes, passes, "{q}: {on:?}");
        }
    }
}

/// What a pass finds is counted in triples, as the scan counts them, also
/// where a subject has many: three quarters of the tags are no selection,
/// although there are only a tenth as many films.
#[test]
fn a_pass_counts_triples() {
    // 4,000 films with 10 tags each, of 500.
    let data = Data::new((0..40_000usize).map(|i| {
        let (film, tag) = (i / 10, i % 10 * 50 + i / 10 % 50);
        (iri(&format!("f{film}")), "tag", lit(&format!("{tag:03}")))
    }));
    for (range, cut) in [("?t < \"375\"", 0), ("?t < \"200\"", 1)] {
        let q = format!("SELECT * WHERE {{ ?f :tag ?t FILTER({range}) }}");
        let off = go(&data, &q, ValueSets::Off, false, Like::Lending);
        let on = go(&data, &q, ValueSets::Auto, false, Like::Lending);
        assert!(on.rows == off.rows, "{q}");
        assert_eq!((on.value_sets, on.passes), (cut, 1), "{q}: {on:?}");
    }
}

/// A cancel is seen while the values are tested, counted and read, and the
/// query fails with it: a set that was being made cuts nothing.
#[test]
fn a_cancelled_query_stops_making_sets() {
    let data = films();
    // 10,000 directors' worth of values: lists to count and to read.
    let q = "SELECT * WHERE { ?f :year ?y . ?f :director ?d FILTER(STR(?d) != \"\") }";
    let query = parse(&format!("{PREFIX}{q}")).unwrap();
    let _mode = value_sets_on_this_thread(ValueSets::Always);
    let run = |trip: u64, lends: bool| {
        let store = Probe {
            trip,
            lends,
            ..Probe::new(&data.store)
        };
        let ev = Evaluator::new(&data.dict, &store)
            .with_topk_options(TopKOptions::NONE)
            .with_cancel(Arc::clone(&store.flag));
        let out = ev.evaluate(&query).map(|_| ());
        let calls = store.asked.borrow().calls;
        (out, calls, store.calls_after.get())
    };
    let (out, all, _) = run(0, false);
    out.unwrap();
    // A list of the objects, a count and a list for each of 2,000.
    assert!(all > 4000, "{all} calls");
    for trip in [1, 2, 500, 1500, 2100, 3000] {
        let (out, _, after) = run(trip, false);
        assert!(
            matches!(out, Err(GStoreError::Cancelled)),
            "{trip}: {out:?}"
        );
        assert!(after <= 1024, "{after} calls after a cancel at {trip}");
    }
    // The first calls where the lists are at hand: to weigh a pass, and to make
    // it. (The one after them is a look-up of the plan's first step: its scan has
    // the triples of the pass.)
    for trip in 1..4 {
        let (out, _, after) = run(trip, true);
        assert!(
            matches!(out, Err(GStoreError::Cancelled)),
            "{trip}: {out:?}"
        );
        assert!(after <= 3, "{after} calls after a cancel at {trip}");
    }
}

/// A text test that would read the string of each row of a predicate reads
/// those of its objects instead, once each and in their order.
#[test]
fn a_text_test_of_all_rows_goes_through_the_objects() {
    let data = films();
    let all = FILMS as u64;
    let title = |test: &str| format!("{{ ?f :title ?t FILTER({test}) }}");
    let some = title("CONTAINS(?t, \"77\")");
    let late = "{ ?f :year ?y . ?f :title ?t FILTER(?y > 1 && CONTAINS(?t, \"77\")) }";
    let twenty: Vec<String> = (0..20).map(|i| format!("\"T{i}\"")).collect();
    let or_listed = format!("CONTAINS(?t, \"77\") || ?t IN ({})", twenty.join(", "));
    for (q, rows) in [
        // Selected, counted and sorted; few pass, none or all.
        (format!("SELECT * WHERE {some}"), 560),
        (format!("SELECT (COUNT(*) AS ?c) WHERE {some}"), 1),
        (format!("SELECT * WHERE {some} ORDER BY ?t LIMIT 9"), 9),
        (
            format!("SELECT * WHERE {}", title("REGEX(?t, \"^t.*77$\", \"i\")")),
            200,
        ),
        (
            format!("SELECT * WHERE {}", title("STRENDS(LCASE(?t), \"no\")")),
            0,
        ),
        (
            format!("SELECT * WHERE {}", title("STRSTARTS(STR(?t), \"T\")")),
            FILMS,
        ),
        // Another test of the values that pass.
        (
            format!(
                "SELECT * WHERE {}",
                title("CONTAINS(?t, \"7\") && STRLEN(?t) = 3")
            ),
            18,
        ),
        // A text test beside a list in one conjunct, however long.
        (format!("SELECT * WHERE {}", title(&or_listed)), 580),
        // Bound by a look-up for each film, none of them dropped before.
        (format!("SELECT * WHERE {late}"), 560),
    ] {
        compare(&data, &q, |off, on| {
            assert_eq!(on.rows.len(), rows, "{q}");
            assert_eq!((off.visited, on.visited), (0, all), "{q}: {on:?}");
            // (And the hundred years, tested once.)
            assert!(on.checks <= all + 100, "{q}: {on:?}");
            assert!(off.checks + 20 >= all, "{q}: {off:?}");
        });
    }
}

/// Where the rows are fewer than the objects, may be fewer, or need not all
/// be read, each row is tested as before.
#[test]
fn a_text_test_of_some_rows_reads_no_other_string() {
    let data = films();
    let some = "CONTAINS(?t, \"77\")";
    for (group, most) in [
        // Rows cut by another set, or by candidates.
        (
            "?f :year ?y . ?f :title ?t FILTER(?y < 1902 && CONTAINS(?t, \"7\"))",
            600,
        ),
        ("?f :title ?t FILTER(CONTAINS(?t, \"T777\"))", 20),
        // Few rows.
        (
            "?f :list ?l . ?f :title ?t FILTER(REGEX(?t, \"7.7\"))",
            2010,
        ),
        // Another test of the row, which may drop it.
        (
            "?f :title ?t FILTER(STRENDS(STR(?f), \"9\") && REGEX(?t, \"7.7\"))",
            22_000,
        ),
        (
            "?f :title ?t FILTER(STR(?f) != STR(?t) && REGEX(?t, \"7.7\"))",
            20_000,
        ),
        // Not decided on the string.
        ("?f :title ?t FILTER(STRLEN(?t) = 2)", 0),
    ] {
        compare(&data, &format!("SELECT * WHERE {{ {group} }}"), |_, on| {
            assert_eq!(on.visited, 0, "{group}: {on:?}");
            assert!(on.checks <= most, "{group}: {on:?}");
        });
    }
    // A reader that stops early (without the options that let it, it reads all).
    for q in [
        format!("SELECT * WHERE {{ ?f :title ?t FILTER({some}) }} LIMIT 5"),
        format!("ASK {{ ?f :title ?t FILTER({some}) }}"),
        format!("ASK {{ ?f :year 1900 FILTER EXISTS {{ ?f :title ?t FILTER({some}) }} }}"),
    ] {
        let on = go(&data, &q, ValueSets::Auto, true, Like::Plain);
        assert_eq!(on.visited, 0, "{q}: {on:?}");
        assert!(on.checks < FILMS as u64 / 10, "{q}: {on:?}");
    }
    // A heap that is full drops the films by their year, which the first scan
    // binds, before the title is looked up; not by the title.
    let sorted = |key: &str| {
        let group = "?f :year ?y . ?f :title ?t FILTER(?y > 1 && CONTAINS(?t, \"7\"))";
        let q = format!("SELECT * WHERE {{ {group} }} ORDER BY {key} ?f LIMIT 5");
        go(&data, &q, ValueSets::Auto, true, Like::Plain)
    };
    for key in ["DESC(?y)", "?y"] {
        let on = sorted(key);
        assert_eq!((on.rows.len(), on.visited), (5, 0), "{key}: {on:?}");
        assert!(on.checks < FILMS as u64 / 10, "{key}: {on:?}");
    }
    assert_eq!(sorted("?t").visited, FILMS as u64);
    // A store over shards lists no objects.
    let q = format!("SELECT * WHERE {{ ?f :title ?t FILTER({some}) }}");
    for streaming in [false, true] {
        let on = go(&data, &q, ValueSets::Auto, streaming, Like::Shards);
        assert_eq!((on.rows.len(), on.visited), (560, 0), "{on:?}");
    }
}

/// A text the plan binds after its first scan is tested beforehand only where
/// the rows of that scan are sure to lead to most of the texts.
#[test]
fn a_text_bound_later_is_tested_first_only_if_the_rows_get_there() {
    // 3,000 things with a title, the first ones of them with a `:some`; other
    // subjects have a `:some`, an `:alien` and a `:both` too. (The plan starts
    // with the smaller predicate; a few titles are of others.)
    let things = (0..3000).flat_map(|i| {
        let (thing, alien) = (iri(&format!("s{i}")), iri(&format!("y{i}")));
        let some = if i < 1000 { &thing } else { &alien }.clone();
        [
            (thing.clone(), "a", int(i % 7)),
            (thing.clone(), "b", int(i % 5)),
            (thing, "title", lit(&format!("T{i}"))),
            (some, "some", int(i % 7)),
            (alien, "alien", int(i % 7)),
        ]
    });
    let others = (0..50).map(|i| (iri(&format!("x{i}")), "title", lit(&format!("T{i}"))));
    let data = Data::new(things.chain(others));
    let text = "REGEX(?t, \"7.7\")";
    for (group, visited) in [
        (format!("?s :a ?a ; :title ?t FILTER({text})"), 3000),
        (
            format!("?s :a ?a ; :title ?t FILTER(?a < 9 && {text})"),
            3000,
        ),
        // The rows the other test leaves.
        (format!("?s :a ?a ; :title ?t FILTER(?a < 1 && {text})"), 0),
        // Subjects without a title, or most of them.
        (format!("?s :alien ?a ; :title ?t FILTER({text})"), 0),
        (format!("?s :some ?a ; :title ?t FILTER({text})"), 0),
        // A pattern, or a test, before.
        (format!("?s :a ?a ; :b ?a ; :title ?t FILTER({text})"), 0),
        (
            format!("?s :a ?a ; :title ?t FILTER(STR(?a) != STR(?t) && {text})"),
            0,
        ),
    ] {
        compare(&data, &format!("SELECT * WHERE {{ {group} }}"), |_, on| {
            assert_eq!(on.visited, visited, "{group}: {on:?}");
        });
    }
}

#[test]
fn a_cancelled_query_stops_testing_objects() {
    let data = films();
    let q = "SELECT * WHERE { ?f :title ?t FILTER(CONTAINS(?t, \"77\")) }";
    // Raised by the list of the objects, the second one asked for (the first
    // would be for a few of them only).
    let store = Probe {
        trip: 2,
        ..Probe::new(&data.store)
    };
    let ev = Evaluator::new(&data.dict, &store).with_cancel(Arc::clone(&store.flag));
    let out = ev.evaluate(&parse(&format!("{PREFIX}{q}")).unwrap());
    assert!(matches!(out, Err(GStoreError::Cancelled)), "{out:?}");
    assert_eq!(store.asked.borrow().object_lists_given, 1);
    let checks = ev.stats().term_checks;
    assert!(checks <= 1024, "{checks} objects tested after the cancel");
}

/// A predicate has more triples than objects, and the store may read them all to
/// list these: not for a plan that starts with far fewer rows.
#[test]
fn a_predicate_is_not_read_to_list_the_objects_for_few_rows() {
    let things = (0..60_000).flat_map(|i| {
        let thing = iri(&format!("s{i}"));
        let few = (i % 10 == 0).then(|| (thing.clone(), "few", int(i)));
        let half = (i % 2 == 0).then(|| (thing.clone(), "half", int(i)));
        [
            Some((thing, "label", lit(&format!("L{}", i / 12)))),
            few,
            half,
        ]
        .into_iter()
        .flatten()
    });
    let data = Data::new(things);
    for (start, lists, visited) in [("few", 0, 0), ("half", 1, 5000)] {
        let q = format!("SELECT * WHERE {{ ?s :{start} ?n ; :label ?l FILTER(REGEX(?l, \"7\")) }}");
        compare(&data, &q, |_, on| {
            let seen = (on.asked.object_lists_given, on.visited);
            assert_eq!(seen, (lists, visited), "{q}: {on:?}");
        });
    }
}

/// The files of a store on disk, removed when dropped — also when the test
/// fails.
struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("kv.wal"));
    }
}

/// Out of core, the objects are read page by page, past the dictionary's cache;
/// but strings that lie apart are left in the cache for the next query.
#[test]
fn strings_far_apart_are_read_through_the_cache() {
    let n = 3000;
    let mut text = String::new();
    let mut line = |s: &str, p: &str, o: String| {
        text.push_str(&format!("<http://ex/{s}> <http://ex/{p}> \"{o}\" .\n"));
    };
    // Ten literals of `:note` between two of `:apart`.
    for i in 0..n {
        line(&format!("a{i}"), "apart", format!("apart {i}"));
        for j in 0..10 {
            line(&format!("n{i}x{j}"), "note", format!("note {i} {j}"));
        }
    }
    let name = format!("gstore_value_sets_work_{}.kv", std::process::id());
    let files = Files(std::env::temp_dir().join(name));
    drop(Files(files.0.clone()));
    let store = DiskStore::build_str(&files.0, 1024, &text).unwrap();
    let eager = store.dictionary().unwrap();
    for (p, objects, kept) in [("apart", n, true), ("note", 10 * n, false)] {
        let q = format!("{PREFIX}SELECT * WHERE {{ ?s :{p} ?t FILTER(REGEX(?t, \"77.7$\")) }}");
        let q = parse(&q).unwrap();
        let run = |dict: &Dictionary| {
            let ev = Evaluator::new(dict, &store);
            (ev.evaluate(&q).unwrap(), ev.stats().values_visited)
        };
        let lazy = Arc::new(DiskDict::open_shared(store.shared_pager()).unwrap());
        let (rows, visited) = run(&Dictionary::from_backing(Arc::clone(&lazy) as _));
        assert_eq!(visited, objects, "{p}");
        assert_eq!((rows, objects), run(&eager), "{p}");
        let cached = lazy.cache_stats().term_entries as u64;
        assert_eq!(cached >= objects, kept, "{p}: {cached}");
        assert!(kept || cached < objects / 10, "{p}: {cached}");
    }
}

/// A bushy plan is over when an operand of it has no solution: left operands
/// that are a small part of it are asked for one before sets are made for the
/// scans of the others.
#[test]
fn an_empty_operand_is_seen_before_sets_are_made() {
    const FILMS: usize = 3000;
    const PERSONS: usize = 2000;
    let mut triples = Vec::new();
    for f in 0..FILMS {
        let film = iri(&format!("f{f}"));
        for k in 0..3 {
            let person = iri(&format!("p{}", (f * 7 + k * 31) % PERSONS));
            triples.push((film.clone(), "actor", person));
        }
        if matches!(f % 14, 4 | 5 | 11) {
            triples.push((iri(&format!("p{}", f % PERSONS)), "wrote", film.clone()));
        }
        if f % 2 == 1 {
            triples.push((film.clone(), "part", iri(&format!("t{}", f % 14))));
        }
    }
    for c in 0..4 * FILMS {
        let series = iri(&format!("g{}", c % 500));
        if c < 500 {
            triples.push((series.clone(), "label", lit(&format!("A{c}"))));
        }
        triples.push((iri(&format!("c{c}")), "of", series));
    }
    for p in 0..PERSONS {
        let person = iri(&format!("p{p}"));
        triples.push((person.clone(), "born", int(1900 + p % 100)));
        triples.push((person.clone(), "name", lit(&format!("N{p}"))));
        if p % 3 == 0 {
            triples.push((person, "alias", lit(&format!("A{}", p % 500))));
        }
    }
    let data = Data::new(triples);
    let q = |year: usize| {
        format!(
            "SELECT * WHERE {{ ?f :actor ?p . ?p :name ?n . ?w :wrote ?f . \
             ?w :born {year} . ?f :part :t5 FILTER(CONTAINS(?n, \"1\")) }}"
        )
    };
    let bushy = gstore::query::optimizer::bushy_plans_on_this_thread;
    let whole = (3 * FILMS) as u64;
    // Films of an odd number have a part, and a writer born in an odd year.
    let before = bushy();
    compare(&data, &q(1912), |off, on| {
        assert!(on.rows.is_empty());
        assert!(off.scanned > whole, "the actors are joined first: {off:?}");
        assert_eq!((on.probes, on.work, on.checks), (1, 0, 0), "{on:?}");
        assert!(on.scanned < whole / 50, "{on:?}");
    });
    assert!(bushy() > before, "a bushy plan");
    // Every scan of a plan with solutions is run as before, and the first
    // operand twice at most.
    compare(&data, &q(1903), |off, on| {
        assert!(!on.rows.is_empty() && on.work > 0, "{on:?}");
        assert_eq!(on.probes, 1, "{on:?}");
        assert!(on.scanned <= off.scanned + off.scanned / 10, "{on:?}");
    });
    // A left operand of one pattern is not asked: the plan reads it first.
    let before = bushy();
    let q = "SELECT * WHERE { ?f :actor ?p . ?p :name ?n . ?w :wrote ?f . ?w :born ?y . \
             ?f :part :t5 FILTER(CONTAINS(?n, \"1\")) }";
    compare(&data, q, |_, on| assert_eq!(on.probes, 0, "{on:?}"));
    assert!(bushy() > before, "a bushy plan");
    // The first operand has a solution, and the second one is a join whose left
    // operand has none.
    let before = bushy();
    let q = "SELECT * WHERE { ?w :wrote ?f . ?w :born 1903 . ?f :part :t5 . ?w :alias ?n . \
             ?g :label ?n . ?c :of ?g FILTER(CONTAINS(?n, \"z\")) }";
    compare(&data, q, |off, on| {
        assert!(on.rows.is_empty());
        assert_eq!((on.probes, on.work), (2, 0), "{on:?}");
        assert!(on.scanned <= off.scanned, "{on:?} {off:?}");
    });
    assert!(bushy() > before, "a bushy plan");
}

/// A reader of ten rows: that most marks pass, those of the scan the plan
/// starts with, does not keep the years from being tested, none of which does.
#[test]
fn a_reader_that_may_stop_early_learns_that_nothing_passes() {
    let data = Data::new((0..12_000).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        // (One mark of twenty is that of nineteen films in twenty.)
        let mark = if f % 20 == 7 { f / 20 % 19 + 1 } else { 0 };
        [
            (film.clone(), "year", int(1900 + f % 100)),
            (film, "mark", int(mark)),
        ]
    }));
    let q = "SELECT * WHERE { ?f :year ?y . ?f :mark ?m \
             FILTER(REGEX(STR(?y), \"^3\") && ?m IN (0, 1)) } LIMIT 10";
    compare(&data, q, |off, on| {
        assert!(off.scanned >= 20_000, "{off:?}");
        assert_eq!(on.scanned, 0, "{on:?}");
    });
}

/// Two years of a hundred may be those of many films: what a set of a later
/// variable spares goes by the films, not by the years.
#[test]
fn sets_of_later_variables_are_priced_by_rows_not_values() {
    const FILMS: usize = 12_000;
    // Of so many films in sixty the years are the last two.
    let films = |popular: usize| {
        Data::new((0..FILMS).flat_map(|f| {
            let film = iri(&format!("f{f}"));
            let year = if f / 199 % 60 < popular {
                1998 + f % 2
            } else {
                1900 + f % 98
            };
            [
                (film.clone(), "year", int(year)),
                (film, "votes", int(f % 199)),
            ]
        }))
    };
    let q = |years: &str| {
        format!(
            "SELECT * WHERE {{ ?f :year ?y . ?f :votes ?v \
             FILTER({years} && ?v != 3 && ?v != 5) }}"
        )
    };
    // Testing the votes pays from about 350 films on. (The most films there are
    // of two years are not counted to the end.)
    let both = (100 + 199) * 128;
    for (popular, tested) in [(1, false), (3, true), (45, true)] {
        let data = films(popular);
        compare(&data, &q("?y > 1997"), |_, on| {
            assert_eq!(on.work >= both, tested, "{popular}: {on:?}");
        });
        compare(&data, &q("?y < 1902"), |_, on| {
            assert_eq!(on.value_sets, 1, "{popular}: {on:?}");
            assert!(on.work < both, "{popular}: {on:?}");
        });
    }
}

/// How many titles have a needle is known before any set is made: the films
/// that have one are looked up where this spares looking up most films of the
/// years, and not where these are few.
#[test]
fn titles_with_a_needle_are_used_beside_a_set_of_years() {
    let data = films();
    let q = |year: usize, needle: &str| {
        format!(
            "SELECT * WHERE {{ ?f :year ?y . ?f :title ?t \
             FILTER(?y > {year} && CONTAINS(?t, \"{needle}\")) }}"
        )
    };
    for (year, needle, used) in [
        // Too many years: as if all films were left.
        (1910, "T12", true),
        // The films of three years are five times as many as these titles.
        (1996, "T77", true),
        // Those of five years are fewer.
        (1994, "T12", false),
    ] {
        let titles = (0..FILMS).filter(|f| format!("T{f}").contains(needle));
        let titles = titles.count() as u64;
        compare(&data, &q(year, needle), |_, on| {
            assert_eq!(on.asked.counts >= titles, used, "{year}: {on:?}");
        });
    }
    // One pass over a pair list at hand finds the films of any number of titles.
    let on = go(
        &data,
        &q(1996, "T12"),
        ValueSets::Auto,
        false,
        Like::Lending,
    );
    let off = go(&data, &q(1996, "T12"), ValueSets::Off, false, Like::Lending);
    assert_eq!(on.rows, off.rows);
    assert_eq!(on.passes, 1, "{on:?}");
}

/// Sets for a variable of the second pattern spare the lookups of the rows that
/// the first scan's own conjunct keeps. Where its values were tested, that is
/// known; else all rows count: an equality may keep most of them.
#[test]
fn sets_of_later_variables_are_priced_by_the_rows_left() {
    const FILMS: usize = 12_000;
    let films = |n: usize| {
        let mut triples = Vec::new();
        for f in 0..n {
            let film = iri(&format!("f{f}"));
            triples.push((film.clone(), "year", int(1900 + f % 100)));
            triples.push((film.clone(), "votes", int(f % 199)));
            triples.push((film.clone(), "code", int(f / 2)));
            if f % 2 == 0 {
                triples.push((film, "score", int(f / 2 % 60)));
            }
        }
        Data::new(triples)
    };
    let data = films(FILMS);
    let q = |years: &str| {
        format!(
            "SELECT * WHERE {{ ?f :year ?y . ?f :votes ?v \
             FILTER({years} && ?v != 3 && ?v != 5) }}"
        )
    };
    // One year of a hundred: the years are tested, the votes are not.
    compare(&data, &q("?y = 1912"), |_, on| {
        assert_eq!(on.value_sets, 1, "{on:?}");
        assert!((100 * 128..199 * 128).contains(&on.work), "{on:?}");
    });
    // Most of them: the votes are tested once each, not for each row.
    compare(&data, &q("?y > 1912"), |_, on| {
        assert!(on.work >= 299 * 128, "{on:?}");
    });
    // Two scores of 60 are left and two years of 100: the plan starts with the
    // few films that have both, not with all that have the score, each of which
    // is looked up.
    let both =
        "SELECT * WHERE { ?f :score ?v . ?f :year ?y FILTER(?v > 57 && ?y IN (1912, 1914)) }";
    compare(&data, both, |off, on| {
        assert!(on.work > 160 * 128, "{on:?}");
        assert!(off.asked.calls >= 200 && on.asked.calls < 20, "{on:?}");
    });
    // Too many codes to test each, and few pass; one film in twenty is of the
    // years. Their set spares the tests of the codes of all others.
    let q = "SELECT * WHERE { ?f :code ?c . ?f :year ?y FILTER(?c IN (7, 77, 777) && ?y > 1994) }";
    compare(&data, q, |off, on| {
        assert!(off.checks > FILMS as u64 / 2, "{off:?}");
        assert_eq!(on.value_sets, 1, "{on:?}");
        assert!(on.checks < off.checks / 10, "{on:?}");
    });
}

/// How many rows an equality keeps is not known where its variable has too many
/// values to test them: a set of a later variable is made whether it keeps one
/// film in a hundred or half of them, and the plan starts from its few rows.
#[test]
fn an_equality_that_was_not_tested_promises_nothing() {
    let data = Data::new((0..3000).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        let year = if f % 2 == 0 { 1900 } else { 1901 + f / 2 % 99 };
        [
            (film.clone(), "year", int(year)),
            (film, "rating", int(f % 97)),
        ]
    }));
    for year in [1900, 1950] {
        let q = format!(
            "SELECT * WHERE {{ ?f :year ?y . ?f :rating ?r FILTER(?y = {year} && ?r > 95) }}"
        );
        compare(&data, &q, |off, on| {
            assert_eq!(on.value_sets, 1, "{on:?}");
            assert!(on.scanned * 10 < off.scanned, "{on:?} {off:?}");
        });
    }
}

/// What the values of a later variable cost does not count against the sets of
/// the first scan's own: one that leaves it few rows is used, though those of the
/// other were tested in vain.
#[test]
fn a_later_variable_leaves_the_first_scan_its_budget() {
    let data = Data::new((0..12_000).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        // (One film in twenty has the mark 7.)
        let mark = if f % 20 == 3 { 7 } else { 8 + f % 149 };
        [
            (film.clone(), "mark", int(mark)),
            (film, "votes", int(f % 187)),
        ]
    }));
    let q = "SELECT * WHERE { ?f :mark ?m . ?f :votes ?v FILTER(?m < 8 && ?v != 3 && ?v != 5) }";
    compare(&data, q, |off, on| {
        assert!(on.work > (150 + 187) * 128, "both were tested: {on:?}");
        assert_eq!(on.value_sets, 1, "{on:?}");
        assert!(on.scanned * 5 < off.scanned, "{on:?} {off:?}");
    });
}

/// A list that has more than constants is walked for each value. A long one is
/// not worth that for all values where the reader may stop before most of them
/// come, or where few rows ask for a variable bound later. A reader of all rows
/// has it walked for each value of the first scan in any case.
#[test]
fn values_are_priced_with_the_list_they_are_compared_with() {
    const FILMS: usize = 24_000;
    let data = Data::new((0..FILMS).flat_map(|f| {
        let film = iri(&format!("f{f}"));
        [
            (film.clone(), "year", int(1900 + f % 100)),
            (film.clone(), "votes", int(f % 199)),
            (film, "flag", int(f % 2)),
        ]
    }));
    // (There are 29 such votes: some members are walked in vain.)
    let list = |n: usize| {
        let list: Vec<String> = (0..n).map(|i| (i * 7).to_string()).collect();
        format!("?v IN ({}, 1/0)", list.join(", "))
    };
    let all = |n: usize| format!("SELECT * WHERE {{ ?f :votes ?v FILTER({}) }}", list(n));
    let auto = |q: &str, streaming| go(&data, q, ValueSets::Auto, streaming, Like::Plain);
    for n in [2, 60, 400] {
        // (The streaming executor is told of a limit, however high.)
        let on = auto(&all(n), false);
        assert!(on.work >= 199 * 128, "every value is tested: {on:?}");
        assert_eq!(
            on.rows,
            go(&data, &all(n), ValueSets::Off, false, Like::Plain).rows
        );
    }
    for (n, tested) in [(2, true), (60, false)] {
        let on = auto(&format!("{} LIMIT 3", all(n)), true);
        assert_eq!(on.rows.len(), 3);
        assert_eq!(on.work >= 199 * 128, tested, "{n}: {on:?}");
    }
    let late = |n: usize| {
        format!(
            "SELECT * WHERE {{ ?f :flag ?g . ?f :votes ?v FILTER(?g > 0 && {}) }}",
            list(n)
        )
    };
    for (n, tested) in [(2, true), (400, false)] {
        compare(&data, &late(n), |_, on| {
            // (Beside those of the flags.)
            let lists = on.asked.object_lists_given;
            assert_eq!(lists == 2, tested, "{n}: {on:?}");
        });
    }
    // `IN` behind a `!` is `NOT IN`, and has a compiled form if its list is one of
    // constants.
    let q = |test: &str| format!("SELECT * WHERE {{ ?f :votes ?v FILTER({test}) }}");
    let constants: Vec<String> = (0..60).map(|i| (i * 7).to_string()).collect();
    let constants = constants.join(", ");
    let not_in = auto(&q(&format!("?v NOT IN ({constants})")), true);
    compare(&data, &q(&format!("!(?v IN ({constants}))")), |_, on| {
        assert_eq!(on.rows, not_in.rows);
        assert_eq!((on.work, on.checks), (not_in.work, not_in.checks));
        assert!(on.checks >= 199, "{on:?}");
    });
}
