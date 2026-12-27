//! The triple store: the six-way index over id-triples.
//!
//! Mirrors gStore's `KVstore` value indexes (`subID2values`, `objID2values`,
//! `preID2values`). gStore stores, per key, a packed byte list; here we keep
//! three sorted adjacency maps that, between them, answer every triple-pattern
//! shape in `O(log n + k)`:
//!
//! | map     | key  | sorted values        | answers                       |
//! |---------|------|----------------------|-------------------------------|
//! | `s2po`  | sub  | `(pred, obj)`        | `s??`, `sp?`, `s?o`, `spo`    |
//! | `o2ps`  | obj  | `(pred, sub)`        | `??o`, `?po`                  |
//! | `p2so`  | pred | `(sub, obj)`         | `?p?`                         |
//!
//! Each triple is stored in all three maps (space-for-speed, as in gStore).
//! Value vectors are kept sorted and de-duplicated, enabling binary-search
//! range scans and sort-merge joins in the query engine.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::model::id::{EntityLiteralId, PredId};
use crate::model::IdTriple;
use crate::signature::Signature;

mod backend;
pub(crate) mod group_counts;
pub(crate) mod list_account;
pub(crate) mod list_cache;
pub(crate) mod list_making;
pub mod overlay;
pub mod read_scope;
pub(crate) mod value_order;

pub use backend::Backend;
#[doc(hidden)]
pub use group_counts::keep_group_counts_from;
pub use group_counts::{GroupCounts, GroupSide, SizeClass};
#[doc(hidden)]
pub use list_cache::KeptListCounts;
pub use overlay::{Overlay, OverlayChanges, OverlayView};
pub use value_order::{KeptOrder, ValueOrder};

use group_counts::KeptGroups;
use value_order::ValueOrders;

std::thread_local! {
    /// See [`bulk_load_sorted`].
    static BULK_LOAD_SORTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many triples the in-memory stores' bulk loads on this thread have
/// sorted into their indexes so far: a load into an empty store sorts its
/// input, one into a non-empty store re-sorts every list, so the whole
/// store. A work counter for scaling tests (review db#15), not an API.
#[doc(hidden)]
pub fn bulk_load_sorted() -> u64 {
    BULK_LOAD_SORTED.with(std::cell::Cell::get)
}

fn count_bulk_load_sorted(n: u64) {
    BULK_LOAD_SORTED.with(|c| c.set(c.get().saturating_add(n)));
}

/// A sorted, de-duplicated adjacency map `key → Vec<(a, b)>`.
type AdjMap<K> = BTreeMap<K, Vec<(u32, u32)>>;

/// The largest [`TripleSource::count_so_by_p`] the query engine takes as
/// exact (a `COUNT(*)` answered from it, a group's conjunct ordered by it):
/// 2³¹. The on-disk store keeps a predicate's count in 32 bits that
/// saturate at `u32::MAX` (an unknown count), and a transaction's overlay
/// adjusts a saturated count by its own deletes and inserts, so the count
/// can drop below `u32::MAX` without being exact; a count below 2³¹ is
/// exact unless a transaction deleted more than 2³¹ triples of the
/// predicate. [`TripleSource::triple_count`] is exact in every store.
pub(crate) const EXACT_COUNT_LIMIT: u64 = 1 << 31;

/// The triples of one predicate with one object (see [`ObjectCounts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectRun {
    /// The object.
    pub obj: EntityLiteralId,
    /// How many triples have it: at least one.
    pub count: u32,
    /// The smallest subject among them — only if
    /// [`ObjectCounts::first_subs`] says so, else 0.
    pub first_sub: EntityLiteralId,
}

/// The triples of one predicate counted by object
/// ([`TripleSource::object_counts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectCounts {
    /// One entry per object of the predicate, ascending by object.
    pub runs: Vec<ObjectRun>,
    /// Whether the runs carry their smallest subjects.
    pub first_subs: bool,
}

/// One of the distinct-value statistics of a [`TripleSource`], for
/// [`TripleSource::distinct_stat_probes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DistinctStat {
    /// [`TripleSource::distinct_subjects`].
    Subjects,
    /// [`TripleSource::distinct_objects`].
    Objects,
    /// [`TripleSource::num_predicates`].
    Predicates,
    /// [`TripleSource::pred_distinct_subj`] of a predicate.
    SubjectsOf(PredId),
    /// [`TripleSource::pred_distinct_obj`] of a predicate.
    ObjectsOf(PredId),
}

/// The triple-access interface the query engine evaluates against. Implemented
/// by the in-memory [`TripleStore`] and the on-disk `DiskStore`, so the same
/// optimizer + executor can run either fully in memory or *streaming* from disk
/// (reading only the index ranges a query touches). Owned `Vec`s keep the disk
/// implementation simple; the in-memory one clones its (small per-key) slices.
///
/// ## Ordering contract
///
/// Every implementor returns its lists in this order, so that plans and the
/// order of solutions never depend on the backend:
///
/// * [`po_by_s`](Self::po_by_s) returns `(p, o)` pairs, [`ps_by_o`](Self::ps_by_o)
///   returns `(p, s)` pairs and [`so_by_p`](Self::so_by_p) returns `(s, o)`
///   pairs — each list sorted ascending by the pair, without duplicates;
/// * [`o_by_sp`](Self::o_by_sp), [`s_by_po`](Self::s_by_po),
///   [`p_by_so`](Self::p_by_so), [`subs_by_p`](Self::subs_by_p),
///   [`objs_by_p`](Self::objs_by_p) and the key lists
///   ([`subject_keys`](Self::subject_keys), [`object_keys`](Self::object_keys))
///   are ascending and duplicate-free;
/// * [`iter_all`](Self::iter_all) returns triples in `(p, s, o)` order.
///
/// ## Count methods (provided)
///
/// The `count_*`, `distinct_p_of_*` and `has_*` methods have defaults that are
/// correct for every implementor (they are defined through the list methods).
/// A backend may override them to answer without materializing the list —
/// [`TripleStore`] does with slice arithmetic, an on-disk store can count a key
/// prefix — but an override must return **exactly** what the default returns,
/// so that the cost model, and with it every plan and solution order, never
/// changes. The query engine also orders a group's conjuncts by these counts
/// ([`count_so_by_p`](Self::count_so_by_p) below 2³¹ — the on-disk store
/// keeps it in 32 bits that saturate, and a transaction's overlay adjusts a
/// saturated count — and [`triple_count`](Self::triple_count) for
/// `?s ?p ?o`, which must equal [`iter_all`](Self::iter_all)'s length) in
/// place of their evaluated sizes. On a read error (reported through
/// [`read_scope::note_read_error`]) the `has_*` methods answer `true`: an id is
/// never treated as unused when in doubt.
///
/// ## Statistics are exact
///
/// The statistics are answers, not estimates: the query engine returns them
/// as the result of `COUNT(*)`, `COUNT(?v)` and `COUNT(DISTINCT ?v)` over one
/// triple pattern, and drops an `OPTIONAL` it can tell from them to match at
/// most once. With `P` the triples of predicate `p`, every implementor
/// returns
///
/// * [`triple_count`](Self::triple_count) — the length of
///   [`iter_all`](Self::iter_all);
/// * [`distinct_subjects`](Self::distinct_subjects),
///   [`distinct_objects`](Self::distinct_objects) and
///   [`num_predicates`](Self::num_predicates) — the number of different
///   subjects, objects and predicates of those triples: the lengths of
///   [`subject_keys`](Self::subject_keys) and
///   [`object_keys`](Self::object_keys), and a predicate without a triple
///   left not counted;
/// * [`pred_distinct_subj`](Self::pred_distinct_subj) and
///   [`pred_distinct_obj`](Self::pred_distinct_obj) — the number of
///   different subjects and objects in `P`: the lengths of
///   [`subs_by_p`](Self::subs_by_p) and [`objs_by_p`](Self::objs_by_p), 0
///   for a predicate without a triple (one no dictionary knows included)
///
/// as of the same instant as its lists: after a delete, inside a
/// transaction, after its rollback and in a reopened store. Per predicate the
/// engine relies on them only while [`count_so_by_p`](Self::count_so_by_p) is
/// below 2³¹ (see above). An implementor that can only estimate one of them
/// must count its list instead.
///
/// A statistic may take work to produce that nothing can cancel.
/// [`distinct_stat_probes`](Self::distinct_stat_probes) says how much, so
/// that the engine can read the triples — which it can stop — instead.
///
/// ## Lazy scans (provided)
///
/// [`for_each_po_by_s`](Self::for_each_po_by_s),
/// [`for_each_o_by_sp`](Self::for_each_o_by_sp),
/// [`for_each_ps_by_o`](Self::for_each_ps_by_o),
/// [`for_each_s_by_po`](Self::for_each_s_by_po),
/// [`for_each_so_by_p`](Self::for_each_so_by_p) and
/// [`for_each_triple`](Self::for_each_triple) hand the entries of the list
/// method they are named after to a visitor, **in the same order**, until it
/// returns [`ControlFlow::Break`] — so a reader that needs only the first
/// few (the streaming executor of `ASK`, `EXISTS` and `LIMIT`) does not pay
/// for the whole list. They return `Break` exactly when the visitor broke.
/// The defaults read the list method and visit it, so they are correct for
/// every implementor; a backend may override them to read lazily (the
/// in-memory store visits its own slices without a copy, an on-disk store
/// reads a key range piece by piece), but an override must visit exactly
/// the list the list method returns, in its order. A read error is handled
/// as the list method handles it (reported, and the visit ends as the list
/// would); a visitor never runs while a backend holds a lock a nested read
/// would need.
///
/// [`for_each_so_by_p_early`](Self::for_each_so_by_p_early) and
/// [`for_each_triple_early`](Self::for_each_triple_early) are the same scans
/// for a reader that will probably break long before the end
/// ([`EarlyReader`]). A store that reads and sorts a whole predicate before
/// its first pair can then go from subject to subject instead, for as long as
/// that is the cheaper way; what the visitor sees is the same. They alone may
/// return `Break` without the visitor's: when the reader says it was
/// cancelled. A store that wraps another one should forward both.
///
/// ## Bounded reads (provided)
///
/// The query engine weighs an access path before it takes it, and the
/// weighing must cost less than what it can save. It asks with a limit:
/// [`count_s_by_po_within`](Self::count_s_by_po_within) and
/// [`count_o_by_sp_within`](Self::count_o_by_sp_within) stop counting past
/// it — an on-disk store counts a key range by reading it, and a value held
/// by most subjects has a range as long as its predicate — and
/// [`objs_by_p_within`](Self::objs_by_p_within) lists a predicate's distinct
/// objects only if they are few and cheap to find. `None` says that the
/// store will not do it; the engine then leaves the access path alone. A
/// store over shards, for which each count is a request that gathers a
/// list, answers `None` always. The defaults count in full (right for a
/// store whose counts are cheap) and list nothing.
/// [`scan_per_lookup`](Self::scan_per_lookup) tells what a whole predicate
/// costs to read against lookups of its subjects,
/// [`lookup_cost`](Self::lookup_cost) what one of those takes, and
/// [`exists_cost`](Self::exists_cost) whether asking for one triple takes less.
///
/// ## Whole-predicate reads (provided)
///
/// [`with_so_by_p`](Self::with_so_by_p) lends the list of
/// [`so_by_p`](Self::so_by_p) instead of returning a copy, and
/// [`object_counts`](Self::object_counts) answers how often each object
/// occurs in it when the store can tell without reading the list. A store
/// that wraps another one should forward both: their defaults are correct,
/// but copy the list and decline. The same goes for
/// [`ids_by_p`](Self::ids_by_p), which lends the subjects or the
/// objects, for [`pair_list_cost`](Self::pair_list_cost), which says what
/// lending the list takes — the engine asks for the list of a predicate it
/// could also look up subject by subject only where that says it may — for
/// [`note_lookups`](Self::note_lookups), which hears of the others, for
/// [`with_so_by_p_for_lookups`](Self::with_so_by_p_for_lookups), which such
/// a reader may take the list with, for
/// [`with_pairs_at_hand`](Self::with_pairs_at_hand), which lends the list
/// only where that takes no work, and for
/// [`subject_runs`](Self::subject_runs), the subjects with their counts
/// where an index has them, and [`by_object`](Self::by_object), the triples
/// in the order of their objects. [`group_counts`](Self::group_counts) keeps
/// what the engine counted in a predicate, for the queries after this one; a
/// wrapper that does not forward it has every query count anew.
pub trait TripleSource {
    /// `s p o` — does this exact triple exist?
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool;
    /// `s ? ?` — `(pred, obj)` pairs for a subject.
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)>;
    /// `s p ?` — objects of `(sub, pred)`.
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId>;
    /// `s ? o` — predicates linking a subject to an object.
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId>;
    /// `? ? o` — `(pred, sub)` pairs for an object.
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)>;
    /// `? p o` — subjects of `(pred, obj)`.
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId>;
    /// `? p ?` — `(sub, obj)` pairs for a predicate.
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)>;
    /// Distinct subjects appearing with a predicate, ascending (see the
    /// [ordering contract](Self#ordering-contract): the query engine cuts
    /// the entities off this list by a binary search).
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId>;
    /// Distinct objects appearing with a predicate, ascending (see the
    /// [ordering contract](Self#ordering-contract): the query engine cuts
    /// the entities off this list by a binary search).
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId>;
    /// All ids that appear as a subject.
    fn subject_keys(&self) -> Vec<EntityLiteralId>;
    /// All ids that appear as an object.
    fn object_keys(&self) -> Vec<EntityLiteralId>;
    /// Total triple count: exact, as are the statistics below (see the trait
    /// docs).
    fn triple_count(&self) -> u64;
    /// Number of distinct subject keys.
    fn distinct_subjects(&self) -> usize;
    /// Number of distinct object keys.
    fn distinct_objects(&self) -> usize;
    /// Number of distinct predicates present.
    fn num_predicates(&self) -> usize;
    /// Number of triples with a predicate (gStore `pre2num`).
    fn pred_card(&self, pred: PredId) -> usize;
    /// Distinct subjects of a predicate (gStore `pre2sub`).
    fn pred_distinct_subj(&self, pred: PredId) -> usize;
    /// Distinct objects of a predicate (gStore `pre2obj`).
    fn pred_distinct_obj(&self, pred: PredId) -> usize;
    /// Every triple (for the all-variable `? ? ?` scan).
    fn iter_all(&self) -> Vec<IdTriple>;

    // ---- provided counts (contract C1) -------------------------------------

    /// `s ? ?` — `po_by_s(sub).len()`.
    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        self.po_by_s(sub).len() as u64
    }
    /// `s p ?` — `o_by_sp(sub, pred).len()`.
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        self.o_by_sp(sub, pred).len() as u64
    }
    /// `s ? o` — `p_by_so(sub, obj).len()`.
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        self.p_by_so(sub, obj).len() as u64
    }
    /// `? ? o` — `ps_by_o(obj).len()`.
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        self.ps_by_o(obj).len() as u64
    }
    /// `? p o` — `s_by_po(pred, obj).len()`.
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        self.s_by_po(pred, obj).len() as u64
    }
    /// `? p ?` — `so_by_p(pred).len()`.
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        self.so_by_p(pred).len() as u64
    }
    /// The number of distinct predicates of subject `sub`: the runs of equal
    /// first components in [`po_by_s`](Self::po_by_s) (sorted by the ordering
    /// contract).
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        distinct_first(&self.po_by_s(sub))
    }
    /// The number of distinct predicates of object `obj`: the runs of equal
    /// first components in [`ps_by_o`](Self::ps_by_o).
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        distinct_first(&self.ps_by_o(obj))
    }
    /// Whether `sub` is the subject of some triple. `true` when the read
    /// failed (see the trait docs).
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        read_scope::true_on_read_error(|| !self.po_by_s(sub).is_empty())
    }
    /// Whether `obj` is the object of some triple. `true` when the read
    /// failed.
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        read_scope::true_on_read_error(|| !self.ps_by_o(obj).is_empty())
    }
    /// Whether some triple has predicate `pred`. `true` when the read failed.
    fn has_predicate(&self, pred: PredId) -> bool {
        read_scope::true_on_read_error(|| !self.so_by_p(pred).is_empty())
    }

    // ---- provided bounded reads (see the trait docs) -----------------------

    /// [`count_s_by_po`](Self::count_s_by_po) if it is at most `limit`, else
    /// `limit + 1`: what it reads is bounded by `limit`, not by the count.
    /// `None`: the store cannot count within a bound.
    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        Some(self.count_s_by_po(pred, obj).min(limit.saturating_add(1)))
    }
    /// [`count_o_by_sp`](Self::count_o_by_sp), bounded as
    /// [`count_s_by_po_within`](Self::count_s_by_po_within) is.
    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        Some(self.count_o_by_sp(sub, pred).min(limit.saturating_add(1)))
    }
    /// [`objs_by_p`](Self::objs_by_p) — exactly its list — when it has at
    /// most `max_ids` ids and the store can make it for about `budget` list
    /// entries of work (a lookup counts as 64), else `None`.
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        let _ = (pred, max_ids, budget);
        None
    }

    /// About how many triples of a predicate the store hands out in one
    /// [`for_each_so_by_p`](Self::for_each_so_by_p) read to its end in the
    /// time of one [`for_each_o_by_sp`](Self::for_each_o_by_sp): with fewer
    /// subjects to find than the predicate has such portions, the query engine
    /// looks each up; with more it reads the predicate. A hint, and cheap to
    /// give (a constant): it never changes an answer.
    fn scan_per_lookup(&self) -> usize {
        64
    }

    /// What looking the objects of one subject up
    /// ([`o_by_sp`](Self::o_by_sp)) costs among many subjects in ascending
    /// order, in the unit of [`pair_list_cost`](Self::pair_list_cost). A hint,
    /// and cheap to give (a constant): it never changes an answer.
    fn lookup_cost(&self) -> u64 {
        64
    }

    /// What an [`exists`](Self::exists) costs for a triple the store does not
    /// have, in the unit of [`pair_list_cost`](Self::pair_list_cost), where
    /// that is far less than looking the objects of its subject up: a filter
    /// answers it. `None` (the default): about as much. A hint, and cheap to
    /// give (a constant): it never changes an answer.
    fn exists_cost(&self) -> Option<u64> {
        None
    }

    /// How many keys the store would look at to answer the distinct-value
    /// statistic `stat` now: 0 for a store that maintains it. The view of a
    /// transaction's changes adjusts its base's statistic by a lookup per
    /// changed key, once until the next change; a store over shards gathers
    /// their keys, and answers with an upper bound of their number. Neither
    /// can be cancelled. A hint, itself cheap to give: it never changes the
    /// answer.
    fn distinct_stat_probes(&self, stat: DistinctStat) -> u64 {
        let _ = stat;
        0
    }

    // ---- provided whole-predicate reads (see the trait docs) ---------------

    /// Lend the list of [`so_by_p`](Self::so_by_p) to `f`, which is called
    /// once: a store that holds the list, or caches it, need not copy it (the
    /// default does). As for the lazy scans, `f` may read the store.
    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        f(&self.so_by_p(pred))
    }
    /// [`with_so_by_p`](Self::with_so_by_p) for a reader that takes the list
    /// in place of lookups about as dear as
    /// [`pair_list_cost`](Self::pair_list_cost), which a store that keeps
    /// lists may treat in another way. (None in this crate does: whether a
    /// list pushes out others does not depend on what it is read for.)
    fn with_so_by_p_for_lookups(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        self.with_so_by_p(pred, f)
    }
    /// The list of [`subs_by_p`](Self::subs_by_p), or of
    /// [`objs_by_p`](Self::objs_by_p): the one the store keeps, not a copy of it,
    /// where it does.
    fn ids_by_p(&self, pred: PredId, side: GroupSide) -> LentIds {
        match side {
            GroupSide::Subject => self.subs_by_p(pred).into(),
            GroupSide::Object => self.objs_by_p(pred).into(),
        }
    }
    /// Lend the list of [`so_by_p`](Self::so_by_p) to `f` if the store has it
    /// at hand — whole, in memory, as of now — and say whether it did: `f` is
    /// called once then, else not at all. For a reader that knows another way
    /// to its triples, which the list only shortens. The question alone costs
    /// next to nothing and has no effect: nothing is read, and unlike
    /// [`pair_list_cost`](Self::pair_list_cost), which a store may answer
    /// with less the next time, it is not taken for a sign that the list is
    /// wanted. (A list that is lent counts as used where a store keeps the
    /// ones used last.) `false` (the default) also for a list a transaction
    /// has changed, which would have to be merged. As for the lazy scans, `f`
    /// may read the store.
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        let _ = (pred, f);
        false
    }
    /// What [`with_so_by_p`](Self::with_so_by_p) of `pred` costs the store
    /// now, before it can lend the list: 0 when it holds the list. The unit
    /// is one list entry copied in memory; one lookup of a subject
    /// (`count_o_by_sp`, `exists`) is taken to cost 64, so an entry that is
    /// read and sorted costs several. `None` (the default) when the store
    /// has no list of its own to price: one over shards gathers it from all
    /// of them. A reader that has the choice should look subjects up then,
    /// unless they are so many that their lookups, each of which asks the
    /// shards too, come dearer still. A store that keeps lists may name less,
    /// the more its readers have [spent](Self::note_lookups) on doing without
    /// this one. A hint, itself cheap to give: it never changes an answer.
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        let _ = pred;
        None
    }
    /// A reader that could have used the list of `pred` found
    /// [`pair_list_cost`](Self::pair_list_cost) too high and has done without
    /// it: that took it `cost`, in the same unit. A store that keeps lists adds
    /// that up, for readers that come back to a list again and again have paid
    /// for it in the end; and it may do a part of that much work on the list
    /// before it returns: less than half of what the reader itself does, and no
    /// more than some milliseconds once the reader is `cancelled`. The default
    /// does nothing. A hint: it never changes an answer.
    fn note_lookups(&self, pred: PredId, cost: u64, cancelled: &dyn Fn() -> bool) {
        let _ = (pred, cost, cancelled);
    }
    /// The entities with every predicate bit of `bits` — a query's seed, see
    /// [`vs_policy`](crate::query::vs_policy) — which `list` makes from the
    /// lists of this store. Those may be whole predicates, so a store that
    /// knows when its contents change may keep the set, and lend it until
    /// then without calling `list`. The default calls it.
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        let _ = bits;
        Arc::new(list())
    }
    /// The subjects of `pred` with the number of its triples each, from an
    /// index that has just that and can be entered at any subject; `None`
    /// (the default) on a store without one. A reader that needs the counts
    /// and no objects skips through the subjects with it where the pair list
    /// would have to be read whole.
    fn subject_runs(&self, pred: PredId) -> Option<Box<dyn SubjectRuns + '_>> {
        let _ = pred;
        None
    }
    /// The triples of `pred` in the order of their objects, from an index
    /// that has them so and can be entered at any triple; `None` (the
    /// default) on a store without one, or where another way to read the
    /// predicate is better. A reader that looks for the triples two
    /// predicates have in common walks through both with it, and needs
    /// neither's list.
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        let _ = pred;
        None
    }
    /// The triples of `pred` counted by object — exactly the runs of equal
    /// objects in [`so_by_p`](Self::so_by_p) sorted by `(o, s)` — when the
    /// store has them in an index that is cheaper to read than the list;
    /// `None` (the default) otherwise. With `first_subs` the answer carries
    /// each object's smallest subject; without, a store may leave them out if
    /// it is faster for that, and says so in the answer. A read error is
    /// reported as the list method reports it.
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        let _ = (pred, first_subs);
        None
    }
    /// How many groups of each size the triples of `pred` form by `side`, and
    /// which the largest are: what `make` gives, which reads the predicate.
    /// It depends on the predicate's triples alone, so a store that knows when
    /// they change may keep the summary, and give it until then without
    /// calling `make`; it must not keep one that was made while a read failed.
    /// With `firsts` the summary has to know the smallest subjects of an
    /// object's groups ([`GroupCounts::firsts`]). `None` when `make` gave none:
    /// it was cancelled, or the predicate is too large. The default calls it.
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        let _ = (pred, side, firsts);
        make().map(Arc::new)
    }
    /// Where the store keeps the distinct objects of `pred` in `ORDER BY` order
    /// for the queries that make and use it; `None` (the default) for a store
    /// that keeps nothing, or while it cannot tell when those objects change.
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        let _ = pred;
        None
    }

    // ---- provided lazy scans (see the trait docs) --------------------------

    /// [`po_by_s`](Self::po_by_s), visited in order until `f` breaks.
    fn for_each_po_by_s(&self, sub: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(self.po_by_s(sub), f)
    }
    /// [`o_by_sp`](Self::o_by_sp), visited in order until `f` breaks.
    fn for_each_o_by_sp(
        &self,
        sub: EntityLiteralId,
        pred: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        visit_ids(self.o_by_sp(sub, pred), f)
    }
    /// The pairs of [`so_by_p`](Self::so_by_p) whose subject is one of `subs`,
    /// ascending and distinct, visited in its order until `f` breaks: the
    /// [`o_by_sp`](Self::o_by_sp) of one after the other. A store that finds the
    /// next one faster from where the last one was overrides it.
    fn for_each_pair_of(
        &self,
        subs: &[EntityLiteralId],
        pred: PredId,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        for &sub in subs {
            self.for_each_o_by_sp(sub, pred, &mut |obj| f(sub, obj))?;
        }
        ControlFlow::Continue(())
    }
    /// [`ps_by_o`](Self::ps_by_o), visited in order until `f` breaks.
    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(self.ps_by_o(obj), f)
    }
    /// [`s_by_po`](Self::s_by_po), visited in order until `f` breaks.
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        visit_ids(self.s_by_po(pred, obj), f)
    }
    /// [`so_by_p`](Self::so_by_p), visited in order until `f` breaks.
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(self.so_by_p(pred), f)
    }
    /// [`iter_all`](Self::iter_all) — every triple in `(p, s, o)` order —
    /// visited until `f` breaks.
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        for t in self.iter_all() {
            f(t)?;
        }
        ControlFlow::Continue(())
    }
    /// [`for_each_so_by_p`](Self::for_each_so_by_p) for a `reader` that may
    /// stop early. A hint: the pairs and their order are the same.
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let _ = reader;
        self.for_each_so_by_p(pred, f)
    }
    /// [`for_each_triple`](Self::for_each_triple) for a `reader` that may
    /// stop early. A hint: the triples and their order are the same.
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        let _ = reader;
        self.for_each_triple(f)
    }
}

/// The reader of a lazy scan that will probably not read it to its end
/// ([`TripleSource::for_each_so_by_p_early`]).
#[derive(Clone, Copy)]
pub struct EarlyReader<'a> {
    /// After how many entries it may stop, at the soonest: with most of a
    /// predicate wanted, reading all of it at once costs the least.
    pub after: usize,
    /// Whether it was cancelled. A store asks now and then while it looks
    /// for entries, also when it finds none, and ends the scan with `Break`
    /// when it says yes (visitors look at their cancel flag themselves, but
    /// only when they are called).
    pub cancelled: &'a dyn Fn() -> bool,
}

impl std::fmt::Debug for EarlyReader<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EarlyReader")
            .field("after", &self.after)
            .finish_non_exhaustive()
    }
}

/// The subjects of one predicate in ascending order
/// ([`TripleSource::subject_runs`]).
pub trait SubjectRuns {
    /// The first subject from `from` on that has a triple of the predicate,
    /// and how many it has (what `count_o_by_sp` answers); `None` when there
    /// is none — or after a read error, which is reported as the store's
    /// other reads report theirs. `from` must not be smaller than in the
    /// call before.
    fn seek(&mut self, from: EntityLiteralId) -> Option<(EntityLiteralId, u64)>;
}

/// The triples of one predicate in ascending order of their object, then
/// their subject ([`TripleSource::by_object`]).
pub trait ByObject {
    /// What coming to the next triple costs, in the unit of
    /// [`TripleSource::pair_list_cost`].
    fn step_cost(&self) -> u64;
    /// What coming to a triple far from the last one costs in that unit.
    fn seek_cost(&self) -> u64;
    /// The first triple from `from` on, as `(object, subject)`; `None` when
    /// there is none — or after a read error, which is reported as the
    /// store's other reads report theirs. `from` must not be smaller than in
    /// the call before.
    fn seek(
        &mut self,
        from: (EntityLiteralId, EntityLiteralId),
    ) -> Option<(EntityLiteralId, EntityLiteralId)>;
    /// The same walk for a reader that means to go through all of the
    /// predicate, or as much of it as another one has objects for: many triples
    /// at once. `None` (the default) where it goes from triple to triple only.
    /// A reader takes this way from the first triple on; where it finds that there
    /// is little next to what it asks for it may go on with [`seek`](Self::seek),
    /// and ends with [`BlocksByObject::end`] all the same.
    fn in_blocks(&mut self) -> Option<&mut dyn BlocksByObject> {
        None
    }
    /// What of the walk lies ready in memory, for a reader that has the choice;
    /// `None` (the default) for nothing.
    fn at_hand(&self) -> Option<PartByObject> {
        None
    }
}

/// The part of a walk by object that a store has in memory
/// ([`ByObject::at_hand`]). A triple is `(object, subject)` here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartByObject {
    /// How many triples, one at least.
    pub triples: u64,
    /// These are all the predicate has from here on, where there need not be one.
    pub from: (EntityLiteralId, EntityLiteralId),
    /// The first one,
    pub first: (EntityLiteralId, EntityLiteralId),
    /// and the last one.
    pub last: (EntityLiteralId, EntityLiteralId),
    /// Whether that is the last one of the predicate, too.
    pub to_end: bool,
}

/// The triples of one predicate by object, many at once
/// ([`ByObject::in_blocks`]).
pub trait BlocksByObject {
    /// The triples from `from` on that lie ready in memory, as
    /// `(object, subject)`, ascending: at least one, unless there is none — or
    /// after a read error, which is reported as the store's other reads report
    /// theirs, or once the reader is `cancelled`. `from` must not be smaller
    /// than in the call before. What was handed out and lies from `from` on is
    /// so again.
    ///
    /// The reader says how many of the triples of the call before it had a use for
    /// (`used`), or may have had. Where those are few the walk had better search
    /// for the next one than read all that lies between.
    fn block(
        &mut self,
        from: (EntityLiteralId, EntityLiteralId),
        used: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> &[(EntityLiteralId, EntityLiteralId)];
    /// The reader is at its end. A store that keeps lists may keep what the walk
    /// has read. The answer is what the walk would have cost with nothing kept, in
    /// the unit of [`TripleSource::pair_list_cost`], and whether the next one like
    /// it will find what it needs in memory.
    fn end(&mut self) -> (u64, bool);
}

/// The visitor of a lazy scan of ids ([`TripleSource::for_each_o_by_sp`],
/// [`TripleSource::for_each_s_by_po`]): `Break` stops the scan.
pub type IdVisitor<'a> = dyn FnMut(u32) -> ControlFlow<()> + 'a;
/// The visitor of a lazy scan of pairs ([`TripleSource::for_each_po_by_s`],
/// [`TripleSource::for_each_ps_by_o`], [`TripleSource::for_each_so_by_p`]),
/// called with the pair's two components in the list method's order.
pub type PairVisitor<'a> = dyn FnMut(u32, u32) -> ControlFlow<()> + 'a;
/// What [`TripleSource::with_so_by_p`] lends its list of pairs to.
pub type PairListVisitor<'a> = dyn FnMut(&[(EntityLiteralId, EntityLiteralId)]) + 'a;
/// A list of ids, ascending, each once ([`TripleSource::ids_by_p`]): one of its
/// own, or one that a store keeps and that is read by several.
#[derive(Debug, Clone)]
pub struct LentIds {
    ids: Lent,
    /// How many of them count, from the first.
    len: usize,
}

#[derive(Debug, Clone)]
enum Lent {
    Own(Vec<EntityLiteralId>),
    Kept(Arc<Vec<EntityLiteralId>>),
}

impl LentIds {
    /// Keep the first `len` ids only. A list the store keeps stays as it is.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }

    /// The ids; copied if the store keeps the list.
    pub fn into_vec(self) -> Vec<EntityLiteralId> {
        self.try_into_vec().unwrap_or_else(|kept| kept.to_vec())
    }

    /// The ids, or the list as it is if the store keeps it.
    pub fn try_into_vec(self) -> std::result::Result<Vec<EntityLiteralId>, LentIds> {
        match self.ids {
            Lent::Own(mut ids) => {
                ids.truncate(self.len);
                Ok(ids)
            }
            ids => Err(LentIds { ids, ..self }),
        }
    }
}

impl std::ops::Deref for LentIds {
    type Target = [EntityLiteralId];

    fn deref(&self) -> &[EntityLiteralId] {
        let ids = match &self.ids {
            Lent::Own(ids) => ids,
            Lent::Kept(ids) => &**ids,
        };
        &ids[..self.len]
    }
}

impl From<Vec<EntityLiteralId>> for LentIds {
    fn from(ids: Vec<EntityLiteralId>) -> LentIds {
        let len = ids.len();
        LentIds {
            ids: Lent::Own(ids),
            len,
        }
    }
}

impl From<Arc<Vec<EntityLiteralId>>> for LentIds {
    fn from(ids: Arc<Vec<EntityLiteralId>>) -> LentIds {
        let len = ids.len();
        LentIds {
            ids: Lent::Kept(ids),
            len,
        }
    }
}

/// The visitor of [`TripleSource::for_each_triple`].
pub type TripleVisitor<'a> = dyn FnMut(IdTriple) -> ControlFlow<()> + 'a;

/// Visit `ids` in order until `f` breaks.
pub(crate) fn visit_ids(
    ids: impl IntoIterator<Item = u32>,
    f: &mut IdVisitor<'_>,
) -> ControlFlow<()> {
    for x in ids {
        f(x)?;
    }
    ControlFlow::Continue(())
}

/// Visit `pairs` in order until `f` breaks.
pub(crate) fn visit_pairs(
    pairs: impl IntoIterator<Item = (u32, u32)>,
    f: &mut PairVisitor<'_>,
) -> ControlFlow<()> {
    for (a, b) in pairs {
        f(a, b)?;
    }
    ControlFlow::Continue(())
}

/// The number of runs of equal first components in `pairs` — the number of
/// distinct first components of a list sorted by them.
pub(crate) fn distinct_first(pairs: &[(u32, u32)]) -> u64 {
    let mut count = 0u64;
    let mut last: Option<u32> = None;
    for &(a, _) in pairs {
        if last != Some(a) {
            count += 1;
            last = Some(a);
        }
    }
    count
}

/// The triple-*mutation* interface — the write counterpart of [`TripleSource`].
/// Implemented by writable backends (the in-memory [`TripleStore`] today; a
/// future RocksDB / MySQL backend) so the [`Database`](crate::Database) facade
/// can insert and delete triples without depending on a concrete storage
/// representation. Kept object-safe (concrete argument/return types only) so a
/// backend can also be held behind `dyn`.
pub trait MutableStore {
    /// Insert one id-triple; returns `true` if it was newly added.
    fn insert(&mut self, t: IdTriple) -> bool;
    /// Remove one id-triple; returns `true` if it existed.
    fn remove(&mut self, t: IdTriple) -> bool;
    /// Bulk-load many id-triples (de-duplicated), rebuilding indexes once.
    fn bulk_load(&mut self, triples: Vec<IdTriple>);
    /// Insert each of `triples`, as [`insert`](Self::insert) of each in
    /// order would: element `i` of the result is what that insert of
    /// `triples[i]` returns (a repeated triple is new at most once), and the
    /// store ends up the same. The default inserts them one by one; a
    /// backend may merge the batch into its indexes at once
    /// ([`TripleStore::insert_many`]).
    fn insert_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        triples.iter().map(|&t| self.insert(t)).collect()
    }
    /// Remove each of `triples`, as [`remove`](Self::remove) of each in order
    /// would (see [`insert_many`](Self::insert_many)).
    fn remove_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        triples.iter().map(|&t| self.remove(t)).collect()
    }
}

/// A complete, writable storage backend: queryable ([`TripleSource`]) and
/// mutable ([`MutableStore`]). The query engine, the cost optimizer, the
/// VS-tree, and the graph-analytics layer all operate purely through these two
/// traits, so the byte-level storage — in-memory maps today, an on-disk B+ tree,
/// or a future RocksDB / MySQL backend — is pluggable without touching anything
/// above this seam. (This is gStore's real core value: the index + optimizer +
/// algorithms, decoupled from where triples physically live.)
pub trait StorageBackend: TripleSource + MutableStore {}
impl<T: TripleSource + MutableStore> StorageBackend for T {}

impl MutableStore for TripleStore {
    fn insert(&mut self, t: IdTriple) -> bool {
        TripleStore::insert(self, t)
    }
    fn remove(&mut self, t: IdTriple) -> bool {
        TripleStore::remove(self, t)
    }
    fn bulk_load(&mut self, triples: Vec<IdTriple>) {
        TripleStore::bulk_load(self, triples)
    }
    fn insert_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        TripleStore::insert_many(self, triples)
    }
    fn remove_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        TripleStore::remove_many(self, triples)
    }
}

impl TripleSource for TripleStore {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        TripleStore::exists(self, sub, pred, obj)
    }
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        TripleStore::po_by_s(self, sub).to_vec()
    }
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        TripleStore::o_by_sp(self, sub, pred)
    }
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        TripleStore::p_by_so(self, sub, obj)
    }
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        TripleStore::ps_by_o(self, obj).to_vec()
    }
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        TripleStore::s_by_po(self, pred, obj)
    }
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        TripleStore::so_by_p(self, pred).to_vec()
    }
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        TripleStore::subs_by_p(self, pred)
    }
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        TripleStore::objs_by_p(self, pred)
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        TripleStore::subject_keys(self).collect()
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        TripleStore::object_keys(self).collect()
    }
    fn triple_count(&self) -> u64 {
        TripleStore::triple_count(self)
    }
    fn distinct_subjects(&self) -> usize {
        TripleStore::distinct_subjects(self)
    }
    fn distinct_objects(&self) -> usize {
        TripleStore::distinct_objects(self)
    }
    fn num_predicates(&self) -> usize {
        TripleStore::num_predicates(self)
    }
    fn pred_card(&self, pred: PredId) -> usize {
        TripleStore::pred_card(self, pred)
    }
    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        TripleStore::pred_distinct_subj(self, pred)
    }
    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        TripleStore::pred_distinct_obj(self, pred)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        TripleStore::iter_all(self).collect()
    }

    // C1: slice arithmetic, no list is materialized. Each equals the default.

    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        TripleStore::po_by_s(self, sub).len() as u64
    }
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        self.data
            .s2po
            .get(&sub)
            .map_or(0, |v| range_by_first(v, pred).len()) as u64
    }
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        // `(p, o)` pairs are unique per subject, so with `o` fixed every
        // matching pair has its own predicate (the default's `dedup` is a no-op).
        self.data
            .s2po
            .get(&sub)
            .map_or(0, |v| v.iter().filter(|&&(_, o)| o == obj).count()) as u64
    }
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        TripleStore::ps_by_o(self, obj).len() as u64
    }
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        self.data
            .o2ps
            .get(&obj)
            .map_or(0, |v| range_by_first(v, pred).len()) as u64
    }
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        TripleStore::so_by_p(self, pred).len() as u64
    }
    // (Counts are binary searches here: the bounded ones keep the defaults.)
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        let distinct = TripleStore::pred_distinct_obj(self, pred);
        if distinct > max_ids {
            return None;
        }
        if distinct as u64 <= budget {
            if let Some(list) = self.data.object_lists.get(pred) {
                return Some(list.to_vec());
            }
        }
        (self.pred_card(pred) as u64 <= budget).then(|| TripleStore::objs_by_p(self, pred))
    }
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        distinct_first(TripleStore::po_by_s(self, sub))
    }
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        distinct_first(TripleStore::ps_by_o(self, obj))
    }
    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        f(TripleStore::so_by_p(self, pred))
    }
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        f(TripleStore::so_by_p(self, pred));
        true
    }
    fn pair_list_cost(&self, _pred: PredId) -> Option<u64> {
        Some(0)
    }
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        if let Some(set) = self.data.entity_sets.get(bits) {
            return set;
        }
        let mut set = list();
        set.shrink_to_fit();
        let set = Arc::new(set);
        self.data.entity_sets.put(bits, &set);
        set
    }
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        let triples = self.count_so_by_p(pred);
        let kept = &self.data.group_counts;
        kept.kept_or_made(0, triples, (pred, side), firsts, make)
    }
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        let objects = move || TripleStore::objs_by_p(self, pred);
        let kept = &self.data.value_orders;
        Some(KeptOrder::new(kept, 0, pred, ORDER_LOOKUP, objects))
    }
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        !TripleStore::po_by_s(self, sub).is_empty()
    }
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        !TripleStore::ps_by_o(self, obj).is_empty()
    }
    fn has_predicate(&self, pred: PredId) -> bool {
        !TripleStore::so_by_p(self, pred).is_empty()
    }

    // Lazy scans: the store's own slices, visited without a copy.

    fn for_each_po_by_s(&self, sub: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(TripleStore::po_by_s(self, sub).iter().copied(), f)
    }
    fn for_each_o_by_sp(
        &self,
        sub: EntityLiteralId,
        pred: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        let run = self
            .data
            .s2po
            .get(&sub)
            .map_or(&[][..], |v| range_by_first(v, pred));
        visit_ids(run.iter().map(|&(_, o)| o), f)
    }
    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(TripleStore::ps_by_o(self, obj).iter().copied(), f)
    }
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        let run = self
            .data
            .o2ps
            .get(&obj)
            .map_or(&[][..], |v| range_by_first(v, pred));
        visit_ids(run.iter().map(|&(_, s)| s), f)
    }
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_pairs(TripleStore::so_by_p(self, pred).iter().copied(), f)
    }
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        for (&pred, pairs) in &self.data.p2so {
            for &(sub, obj) in pairs {
                f(IdTriple::new(sub, pred, obj))?;
            }
        }
        ControlFlow::Continue(())
    }
}

/// The triple store. Holds three redundant sorted indexes plus a triple count.
///
/// It also keeps, per predicate, its number of distinct subjects and objects
/// (gStore's `pre2sub` / `pre2obj`), maintained exactly by every mutation, so
/// the cost model reads them in O(log P) instead of scanning the predicate's
/// triples on every query. They are derived data: not serialized (`store.bin`
/// holds exactly the four index fields) and recomputed when a store is read.
///
/// ## Copy-on-write
///
/// The indexes live in one reference-counted `StoreData`: [`Clone`] is O(1)
/// — the clone shares them — which makes a transaction's read snapshot
/// (`/begin`) and a [`ConcurrentDb`](crate::concurrent::ConcurrentDb)
/// publish cheap. The first mutation of a shared store copies the indexes
/// once (O(triples), like `Arc::make_mut`); later mutations of the now
/// unshared store are in place. A mutation that changes nothing (inserting a
/// present triple, removing an absent one, an empty or all-present bulk
/// load) never copies. A clone never observes a later mutation of the store
/// it was taken from, nor that store one of the clone's.
///
/// A store that is cloned and then mutated over and over (a writer that
/// publishes a snapshot after every update) can keep the copy it was copied
/// from as a *spare*, with a journal of the mutations applied since
/// ([`keep_spare_copies`](Self::keep_spare_copies)): the next time the store
/// must copy, a spare that no clone holds any more is brought up to date by
/// replaying the journal — O(changes) instead of O(triples). The price is a
/// second copy of the indexes in memory. Off by default.
///
/// Serialization and [`Debug`](std::fmt::Debug) are those of the fields of
/// before the indexes were shared, byte for byte.
#[derive(Default)]
pub struct TripleStore {
    data: Arc<StoreData>,
    /// The spare copy, when enabled (never cloned, never serialized).
    spare: OnceLock<Box<SpareSlot>>,
}

/// The indexes of a [`TripleStore`]: its fields of before it was
/// copy-on-write, in the same order, with the same derives and the same
/// serialized form.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(from = "TripleStoreData", rename = "TripleStore")]
struct StoreData {
    /// sub → sorted [(pred, obj)]
    s2po: AdjMap<EntityLiteralId>,
    /// obj → sorted [(pred, sub)]
    o2ps: AdjMap<EntityLiteralId>,
    /// pred → sorted [(sub, obj)]
    p2so: AdjMap<PredId>,
    triple_count: u64,
    /// pred → (distinct subjects, distinct objects); an entry per predicate
    /// that has triples.
    #[serde(skip)]
    pred_stats: BTreeMap<PredId, (usize, usize)>,
    /// The distinct objects of predicates that have few, listed once.
    #[serde(skip)]
    object_lists: ObjectLists,
    /// The entities with the predicate bits of queries, listed once.
    #[serde(skip)]
    entity_sets: EntitySets,
    /// The predicates' groups by size, as counted for queries. A change drops
    /// those of its predicate; a copy of the indexes takes them along.
    #[serde(skip)]
    group_counts: KeptGroups,
    /// The distinct objects of predicates in `ORDER BY` order. A change of
    /// those objects drops the order; a copy of the indexes takes the others
    /// along.
    #[serde(skip)]
    value_orders: ValueOrders,
}

/// The distinct objects of `pred` change: what was made of them goes.
fn forget_objects(lists: &mut ObjectLists, orders: &mut ValueOrders, pred: PredId) {
    lists.forget(pred);
    orders.forget(pred);
}

/// The cost of finding the triples of a subject or an object, for
/// [`KeptOrder`].
const ORDER_LOOKUP: u64 = 96;

/// The distinct objects of the predicates with few of them for their
/// triples (a year, a type, a country), as asked for: the indexes have no
/// `pred → obj` order, so making such a list reads the whole predicate. An
/// entry is the list as of the indexes it stands beside: whatever changes a
/// predicate's number of distinct objects drops its entry, and nothing else
/// changes the list. A copy of the indexes takes the entries along (they are
/// shared), so a store published after a small write keeps them.
///
/// Bounded: only the list of a predicate with at least
/// [`OBJECT_LIST_TRIPLES`] triples is kept, if it has at most
/// [`OBJECT_LIST_IDS`] ids and at most one per [`OBJECT_LIST_SAVING`]
/// triples; so all lists together stay well below the indexes, and they
/// never exceed [`OBJECT_LISTS_BYTES`].
/// The lock is held to look up or to add an entry, never while a list is
/// made; after a panic under it the lists are not used again.
#[derive(Default)]
struct ObjectLists(Mutex<ObjectListsInner>);

#[derive(Default, Clone)]
struct ObjectListsInner {
    lists: HashMap<PredId, Arc<[EntityLiteralId]>>,
    /// The bytes the lists are charged ([`ObjectLists::cost`]).
    bytes: usize,
}

/// The triples of the smallest predicate whose list [`ObjectLists`] keeps.
const OBJECT_LIST_TRIPLES: usize = 4096;
/// The longest list [`ObjectLists`] keeps, in ids.
const OBJECT_LIST_IDS: usize = 1 << 16;
/// A list is kept when its predicate has at least this many triples per id.
const OBJECT_LIST_SAVING: usize = 16;
/// The most bytes the lists of one store may take together; when a list
/// would exceed it, the others are dropped.
const OBJECT_LISTS_BYTES: usize = 16 << 20;

impl ObjectLists {
    /// What an entry of `ids` ids costs: they, and the entry around them.
    fn cost(ids: usize) -> usize {
        ids * std::mem::size_of::<EntityLiteralId>() + 64
    }

    /// Whether the list of a predicate with `triples` triples and `ids`
    /// distinct objects is worth keeping.
    fn keeps(triples: usize, ids: usize) -> bool {
        triples >= OBJECT_LIST_TRIPLES
            && ids <= OBJECT_LIST_IDS
            && ids.saturating_mul(OBJECT_LIST_SAVING) <= triples
    }

    fn get(&self, pred: PredId) -> Option<Arc<[EntityLiteralId]>> {
        let inner = self.0.lock().ok()?;
        inner.lists.get(&pred).cloned()
    }

    fn put(&self, pred: PredId, list: &[EntityLiteralId]) {
        let list: Arc<[EntityLiteralId]> = list.into();
        let cost = ObjectLists::cost(list.len());
        let Ok(mut inner) = self.0.lock() else {
            return;
        };
        if inner.lists.contains_key(&pred) {
            return;
        }
        if inner.bytes + cost > OBJECT_LISTS_BYTES {
            *inner = ObjectListsInner::default();
        }
        inner.bytes += cost;
        inner.lists.insert(pred, list);
    }

    /// `pred` gained or lost a distinct object.
    fn forget(&mut self, pred: PredId) {
        if let Ok(inner) = self.0.get_mut() {
            if !inner.lists.is_empty() {
                if let Some(gone) = inner.lists.remove(&pred) {
                    inner.bytes -= ObjectLists::cost(gone.len());
                }
            }
        }
    }
}

impl Clone for ObjectLists {
    fn clone(&self) -> ObjectLists {
        ObjectLists(Mutex::new(
            self.0.lock().map(|inner| inner.clone()).unwrap_or_default(),
        ))
    }
}

impl std::fmt::Debug for ObjectLists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lists = self.0.lock().map_or(0, |inner| inner.lists.len());
        f.debug_struct("ObjectLists")
            .field("lists", &lists)
            .finish()
    }
}

/// The sets [`TripleSource::listed_entities`] made for the queries that asked
/// for them, by their predicate bits; any change of the store drops them all.
/// As with [`ObjectLists`], a copy of the indexes takes them along, the lock
/// is not held while a set is made, and after a panic under it the sets are
/// not used again.
///
/// Bounded by [`ENTITY_SETS_BYTES`]; when a set would exceed it, the others
/// are dropped.
#[derive(Default)]
struct EntitySets(Mutex<EntitySetsInner>);

#[derive(Default, Clone)]
struct EntitySetsInner {
    sets: HashMap<Signature, Arc<Vec<EntityLiteralId>>>,
    /// The bytes the sets are charged ([`EntitySets::cost`]).
    bytes: usize,
}

/// The most bytes the [`EntitySets`] of one store may take together.
const ENTITY_SETS_BYTES: usize = 32 << 20;

impl EntitySets {
    /// What an entry of capacity `ids` costs: they, and the entry around them.
    fn cost(ids: usize) -> usize {
        ids * std::mem::size_of::<EntityLiteralId>() + 256
    }

    fn get(&self, bits: &Signature) -> Option<Arc<Vec<EntityLiteralId>>> {
        self.0.lock().ok()?.sets.get(bits).cloned()
    }

    fn put(&self, bits: &Signature, set: &Arc<Vec<EntityLiteralId>>) {
        let cost = EntitySets::cost(set.capacity());
        let Ok(mut inner) = self.0.lock() else {
            return;
        };
        if cost > ENTITY_SETS_BYTES || inner.sets.contains_key(bits) {
            return;
        }
        if inner.bytes + cost > ENTITY_SETS_BYTES {
            *inner = EntitySetsInner::default();
        }
        inner.bytes += cost;
        inner.sets.insert(*bits, Arc::clone(set));
    }

    /// The store changes.
    fn clear(&mut self) {
        if let Ok(inner) = self.0.get_mut() {
            if !inner.sets.is_empty() {
                *inner = EntitySetsInner::default();
            }
        }
    }
}

impl Clone for EntitySets {
    fn clone(&self) -> EntitySets {
        EntitySets(Mutex::new(
            self.0.lock().map(|inner| inner.clone()).unwrap_or_default(),
        ))
    }
}

impl std::fmt::Debug for EntitySets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sets = self.0.lock().map_or(0, |inner| inner.sets.len());
        f.debug_struct("EntitySets").field("sets", &sets).finish()
    }
}

/// The serialized form of a [`TripleStore`] (its four index fields, as
/// derived before the statistics existed); read back through `From`, which
/// recomputes the statistics.
#[derive(Serialize, Deserialize)]
#[serde(rename = "TripleStore")]
struct TripleStoreData {
    s2po: AdjMap<EntityLiteralId>,
    o2ps: AdjMap<EntityLiteralId>,
    p2so: AdjMap<PredId>,
    triple_count: u64,
}

impl From<TripleStoreData> for StoreData {
    fn from(d: TripleStoreData) -> StoreData {
        let mut store = StoreData {
            s2po: d.s2po,
            o2ps: d.o2ps,
            p2so: d.p2so,
            triple_count: d.triple_count,
            pred_stats: BTreeMap::new(),
            object_lists: ObjectLists::default(),
            entity_sets: EntitySets::default(),
            group_counts: KeptGroups::default(),
            value_orders: ValueOrders::default(),
        };
        store.recompute_pred_stats();
        store
    }
}

impl Clone for TripleStore {
    /// O(1): the clone shares the indexes (see the type docs). A spare copy
    /// stays with the original.
    fn clone(&self) -> TripleStore {
        TripleStore {
            data: Arc::clone(&self.data),
            spare: OnceLock::new(),
        }
    }
}

impl std::fmt::Debug for TripleStore {
    /// The fields of the indexes under the name `TripleStore` (the derived
    /// `Debug` of before).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = &*self.data;
        f.debug_struct("TripleStore")
            .field("s2po", &d.s2po)
            .field("o2ps", &d.o2ps)
            .field("p2so", &d.p2so)
            .field("triple_count", &d.triple_count)
            .field("pred_stats", &d.pred_stats)
            .finish()
    }
}

impl Serialize for TripleStore {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.data.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TripleStore {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The serialized form directly (as the derive of before read it).
        TripleStoreData::deserialize(deserializer)
            .map(|d| TripleStore::from_data(StoreData::from(d)))
    }
}

/// One journaled mutation of a store that keeps a spare copy.
#[derive(Clone, Copy)]
enum Change {
    Insert(IdTriple),
    Remove(IdTriple),
}

impl Change {
    fn triple(self) -> IdTriple {
        match self {
            Change::Insert(t) | Change::Remove(t) => t,
        }
    }

    fn is_insert(self) -> bool {
        matches!(self, Change::Insert(_))
    }
}

/// A [`TripleStore`]'s spare copy, when it keeps one (see
/// [`keep_spare_copies`](TripleStore::keep_spare_copies)).
#[derive(Default)]
struct SpareSlot {
    spare: Option<Spare>,
}

/// The indexes a store was last copied from and the mutations applied to
/// the store since: replaying `journal` on `old` gives the store's indexes.
struct Spare {
    old: Arc<StoreData>,
    journal: Vec<Change>,
}

/// A journal longer than this plus an eighth of the triples is dropped with
/// its spare: copying the indexes afresh is then about as cheap as a replay.
const SPARE_JOURNAL_SLACK: usize = 4096;

/// Insert `value` into a sorted vector if absent. Returns `true` if inserted.
fn sorted_insert(vec: &mut Vec<(u32, u32)>, value: (u32, u32)) -> bool {
    match vec.binary_search(&value) {
        Ok(_) => false,
        Err(pos) => {
            vec.insert(pos, value);
            true
        }
    }
}

/// Remove `value` from a sorted vector if present. Returns `true` if removed.
/// A list left using less than a quarter of its allocation gives the rest
/// back.
fn sorted_remove(vec: &mut Vec<(u32, u32)>, value: (u32, u32)) -> bool {
    match vec.binary_search(&value) {
        Ok(pos) => {
            vec.remove(pos);
            if vec.len() < vec.capacity() / 4 {
                vec.shrink_to_fit();
            }
            true
        }
        Err(_) => false,
    }
}

/// Merge `run` — sorted, without repeats, none of its values in `vec` — into
/// the sorted `vec`. Only the values of `vec` after `run`'s first value
/// move, each once, in one block copy per value of `run`; inserting the
/// values one by one ([`sorted_insert`]) would move that tail once per
/// value.
fn merge_sorted_into(vec: &mut Vec<(u32, u32)>, run: &[(u32, u32)]) {
    let Some(&first) = run.first() else {
        return;
    };
    if vec.last().is_none_or(|&last| last < first) {
        vec.extend_from_slice(run);
        return;
    }
    let old_len = vec.len();
    vec.resize(old_len + run.len(), (0, 0));
    // `vec[..hi]` holds the old values not placed yet, `vec[dst..]` the
    // merged tail; `dst - hi` values of `run` are left to place.
    let mut hi = old_len;
    let mut dst = vec.len();
    for (left, &value) in run.iter().enumerate().rev() {
        let pos = vec[..hi].partition_point(|&e| e < value);
        debug_assert!(pos == hi || vec[pos] != value, "a merged value is new");
        let moved = hi - pos;
        vec.copy_within(pos..hi, dst - moved);
        dst -= moved + 1;
        hi = pos;
        vec[dst] = value;
        if hi == 0 {
            // Every old value is placed: the rest of `run` comes first.
            vec[..left].copy_from_slice(&run[..left]);
            return;
        }
    }
}

/// Remove `run` — sorted, without repeats, every value in `vec` — from the
/// sorted `vec` in one pass: only the values after `run`'s first value
/// move, each once. A list left using less than a quarter of its allocation
/// gives the rest back (as [`sorted_remove`]).
///
/// A value of `run` that `vec` does not hold is skipped, in every build
/// (review db#19: the presence check was a `debug_assert`, so a release
/// build removed the next larger element in its place).
fn remove_sorted_from(vec: &mut Vec<(u32, u32)>, run: &[(u32, u32)]) {
    let Some(&first) = run.first() else {
        return;
    };
    // `vec[..write]` is final; `vec[read..]` is still to be scanned.
    let mut read = vec.partition_point(|&e| e < first);
    let mut write = read;
    for &value in run {
        let pos = read + vec[read..].partition_point(|&e| e < value);
        vec.copy_within(read..pos, write);
        write += pos - read;
        // `vec[pos]` is the first element not below `value`: it goes only
        // when it is `value` itself.
        read = if vec.get(pos) == Some(&value) {
            pos + 1
        } else {
            pos
        };
    }
    let len = vec.len();
    vec.copy_within(read..len, write);
    vec.truncate(write + (len - read));
    if vec.len() < vec.capacity() / 4 {
        vec.shrink_to_fit();
    }
}

#[cfg(test)]
mod remove_sorted_from_tests {
    use super::remove_sorted_from;

    /// Review db#19: a value the list does not hold removes nothing — not
    /// its successor — in every build.
    #[test]
    fn an_absent_value_removes_nothing() {
        let mut v = vec![(1, 1), (3, 3), (5, 5), (7, 7)];
        remove_sorted_from(&mut v, &[(2, 2), (5, 5), (9, 9)]);
        assert_eq!(v, [(1, 1), (3, 3), (7, 7)]);
        let mut v = vec![(1, 1), (3, 3)];
        remove_sorted_from(&mut v, &[(0, 0), (4, 4)]);
        assert_eq!(v, [(1, 1), (3, 3)]);
        let mut v = vec![(1, 1), (3, 3), (5, 5)];
        remove_sorted_from(&mut v, &[(1, 1), (3, 3), (5, 5)]);
        assert!(v.is_empty());
    }
}

/// An adjacency map from `(key, value)` pairs sorted by key, then value, and
/// free of duplicates: one exactly sized list per run of equal keys.
fn group_sorted(pairs: impl Iterator<Item = (u32, (u32, u32))> + Clone) -> AdjMap<u32> {
    let mut runs: Vec<(u32, Vec<(u32, u32)>)> = Vec::new();
    let mut it = pairs.peekable();
    while let Some(&(key, _)) = it.peek() {
        // Count the run first, so its list is allocated once, at its size.
        let len = it.clone().take_while(|&(k, _)| k == key).count();
        let mut list = Vec::with_capacity(len);
        list.extend(it.by_ref().take(len).map(|(_, v)| v));
        runs.push((key, list));
    }
    // Sorted, unique keys: the map is built in one pass.
    runs.into_iter().collect()
}

/// How many of `triples` each predicate has, by id up to the largest, if the ids
/// are few beside the triples: then [`deal_by_predicate`] is faster than a
/// sort. With a predicate for every few triples it is not, and the counters
/// would take more room than the triples of a small store with a few large
/// predicate ids (a named graph of a large database).
fn few_predicates(triples: &[IdTriple]) -> Option<Vec<usize>> {
    const TRIPLES_PER_ID: usize = 16;
    let most = triples.len() / TRIPLES_PER_ID;
    let ids = triples.iter().map(|t| t.pred as usize + 1).max()?;
    if ids > most {
        return None;
    }
    let mut counts = vec![0; ids];
    for t in triples {
        counts[t.pred as usize] += 1;
    }
    Some(counts)
}

/// The predicate map of a store from its subject map: `(sub, obj)` pairs per
/// predicate, exactly sized lists. The subject map lists its triples in
/// `(sub, pred, obj)` order, so each predicate gets its pairs in their order.
/// `counts` says how many each has ([`few_predicates`]).
fn deal_by_predicate(s2po: &AdjMap<EntityLiteralId>, counts: Vec<usize>) -> AdjMap<PredId> {
    let mut lists: Vec<Vec<(u32, u32)>> = counts.into_iter().map(Vec::with_capacity).collect();
    for (&sub, po) in s2po {
        for &(pred, obj) in po {
            lists[pred as usize].push((sub, obj));
        }
    }
    (0..)
        .zip(lists)
        .filter(|(_, list)| !list.is_empty())
        .collect()
}

/// Sort triples that are in `(sub, pred, obj)` order by `(obj, pred, sub)`:
/// long inputs by a stable sort by predicate, then by object, which leaves
/// equal ones in subject order. An input whose objects ascend or descend with
/// its subjects is one run for the comparison sort, which only passes over it.
fn sort_spo_by_object(triples: &mut Vec<IdTriple>) {
    // Below this the counters of the radix sort cost more than it saves.
    const RADIX_MIN: usize = 1 << 13;
    let ops_key = |t: &IdTriple| (t.obj, t.pred, t.sub);
    let one_run = triples.is_sorted_by_key(ops_key)
        || triples.is_sorted_by_key(|t| std::cmp::Reverse(ops_key(t)));
    if one_run || triples.len() < RADIX_MIN {
        triples.sort_unstable_by_key(ops_key);
        return;
    }
    let mut spare = Vec::new();
    radix_sort_by_id(triples, &mut spare, |t| t.pred);
    radix_sort_by_id(triples, &mut spare, |t| t.obj);
}

/// Sort `triples` by the id `id` picks, keeping the order of those it is equal
/// for: a least-significant-digit radix sort in up to three passes of eleven
/// bits, skipping the digits all ids share (dense ids share the high ones).
/// `spare` takes the place of `triples` and back.
fn radix_sort_by_id(
    triples: &mut Vec<IdTriple>,
    spare: &mut Vec<IdTriple>,
    id: impl Fn(&IdTriple) -> u32,
) {
    const BITS: usize = 11;
    let digit = |t: &IdTriple, pass: usize| (id(t) >> (pass * BITS)) as usize % (1 << BITS);
    let mut counts = vec![[0usize; 1 << BITS]; u32::BITS.div_ceil(BITS as u32) as usize];
    for t in triples.iter() {
        for (pass, counts) in counts.iter_mut().enumerate() {
            counts[digit(t, pass)] += 1;
        }
    }
    for (pass, counts) in counts.iter_mut().enumerate() {
        if counts.contains(&triples.len()) {
            continue;
        }
        // From the number of triples with each digit to the place of the
        // first of them.
        let mut start = 0;
        for count in counts.iter_mut() {
            start += std::mem::replace(count, start);
        }
        spare.resize(triples.len(), IdTriple::new(0, 0, 0));
        for t in triples.iter() {
            let at = &mut counts[digit(t, pass)];
            spare[*at] = *t;
            *at += 1;
        }
        std::mem::swap(triples, spare);
    }
}

/// The `(sub, pred, obj)` order of a triple.
fn spo_key(t: &IdTriple) -> (u32, u32, u32) {
    (t.sub, t.pred, t.obj)
}

/// Return the slice of `vec` whose first component equals `first`.
/// `vec` must be sorted ascending by `(first, second)`.
fn range_by_first(vec: &[(u32, u32)], first: u32) -> &[(u32, u32)] {
    let lo = vec.partition_point(|&(a, _)| a < first);
    let hi = vec.partition_point(|&(a, _)| a <= first);
    &vec[lo..hi]
}

impl StoreData {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        self.s2po
            .get(&sub)
            .is_some_and(|v| v.binary_search(&(pred, obj)).is_ok())
    }

    /// Replay `journal`, the changes made (in order) to the store whose
    /// earlier state this is. Each change changed that store, so it changes
    /// this copy the same way; a run of inserts (or of removes) is applied
    /// as one batch — its triples are distinct, each absent (present) when
    /// the run starts.
    fn replay(&mut self, journal: &[Change]) {
        let mut batch: Vec<IdTriple> = Vec::new();
        let mut rest = journal;
        while let Some(&first) = rest.first() {
            let insert = first.is_insert();
            let n = rest.iter().take_while(|c| c.is_insert() == insert).count();
            if n == 1 {
                let changed = if insert {
                    self.insert(first.triple())
                } else {
                    self.remove(first.triple())
                };
                debug_assert!(changed, "a journaled change replays as a change");
            } else {
                batch.clear();
                batch.extend(rest[..n].iter().map(|c| c.triple()));
                batch.sort_unstable_by_key(spo_key);
                if insert {
                    self.insert_new(&mut batch);
                } else {
                    self.remove_present(&mut batch);
                }
            }
            rest = &rest[n..];
        }
    }

    fn insert(&mut self, t: IdTriple) -> bool {
        let IdTriple { sub, pred, obj } = t;
        let po = self.s2po.entry(sub).or_default();
        let inserted = sorted_insert(po, (pred, obj));
        if !inserted {
            return false;
        }
        // The first `(sub, pred, _)` / `(_, pred, obj)` adds a distinct
        // subject / object to `pred`.
        let new_subject = range_by_first(po, pred).len() == 1;
        let ps = self.o2ps.entry(obj).or_default();
        sorted_insert(ps, (pred, sub));
        let new_object = range_by_first(ps, pred).len() == 1;
        sorted_insert(self.p2so.entry(pred).or_default(), (sub, obj));
        let stat = self.pred_stats.entry(pred).or_default();
        stat.0 += usize::from(new_subject);
        stat.1 += usize::from(new_object);
        if new_object {
            forget_objects(&mut self.object_lists, &mut self.value_orders, pred);
        }
        self.group_counts.forget(pred);
        self.entity_sets.clear();
        self.triple_count += 1;
        true
    }

    fn remove(&mut self, t: IdTriple) -> bool {
        let IdTriple { sub, pred, obj } = t;
        let (existed, last_subject) = match self.s2po.get_mut(&sub) {
            Some(v) => {
                let removed = sorted_remove(v, (pred, obj));
                (removed, removed && range_by_first(v, pred).is_empty())
            }
            None => (false, false),
        };
        if !existed {
            return false;
        }
        let mut last_object = false;
        if let Some(v) = self.o2ps.get_mut(&obj) {
            sorted_remove(v, (pred, sub));
            last_object = range_by_first(v, pred).is_empty();
        }
        if let Some(v) = self.p2so.get_mut(&pred) {
            sorted_remove(v, (sub, obj));
        }
        if let Some(stat) = self.pred_stats.get_mut(&pred) {
            stat.0 -= usize::from(last_subject);
            stat.1 -= usize::from(last_object);
        }
        if last_object {
            forget_objects(&mut self.object_lists, &mut self.value_orders, pred);
        }
        self.group_counts.forget(pred);
        self.entity_sets.clear();
        self.prune_empty(sub, pred, obj);
        self.triple_count -= 1;
        true
    }

    /// Insert `triples` — sorted by `(sub, pred, obj)`, distinct, none in
    /// the store — merging each touched list's new entries in one pass
    /// ([`merge_sorted_into`]). The result, statistics included, is that of
    /// [`insert`](Self::insert) of each. `triples` is left sorted by
    /// `(pred, sub, obj)`.
    fn insert_new(&mut self, triples: &mut [IdTriple]) {
        self.entity_sets.clear();
        let mut run: Vec<(u32, u32)> = Vec::new();
        for group in triples.chunk_by(|a, b| a.sub == b.sub) {
            let list = self.s2po.entry(group[0].sub).or_default();
            // A predicate the subject did not have gains a distinct subject.
            for same in group.chunk_by(|a, b| a.pred == b.pred) {
                if range_by_first(list, same[0].pred).is_empty() {
                    self.pred_stats.entry(same[0].pred).or_default().0 += 1;
                }
            }
            run.clear();
            run.extend(group.iter().map(|t| (t.pred, t.obj)));
            merge_sorted_into(list, &run);
        }
        triples.sort_unstable_by_key(|t| (t.obj, t.pred, t.sub));
        for group in triples.chunk_by(|a, b| a.obj == b.obj) {
            let list = self.o2ps.entry(group[0].obj).or_default();
            for same in group.chunk_by(|a, b| a.pred == b.pred) {
                if range_by_first(list, same[0].pred).is_empty() {
                    self.pred_stats.entry(same[0].pred).or_default().1 += 1;
                    let pred = same[0].pred;
                    forget_objects(&mut self.object_lists, &mut self.value_orders, pred);
                }
            }
            run.clear();
            run.extend(group.iter().map(|t| (t.pred, t.sub)));
            merge_sorted_into(list, &run);
        }
        triples.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
        for group in triples.chunk_by(|a, b| a.pred == b.pred) {
            run.clear();
            run.extend(group.iter().map(|t| (t.sub, t.obj)));
            merge_sorted_into(self.p2so.entry(group[0].pred).or_default(), &run);
            self.group_counts.forget(group[0].pred);
        }
        self.triple_count += triples.len() as u64;
    }

    /// Remove `triples` — sorted by `(sub, pred, obj)`, distinct, all in the
    /// store — from each touched list in one pass ([`remove_sorted_from`]).
    /// The result, statistics and pruning included, is that of
    /// [`remove`](Self::remove) of each. `triples` is left sorted by
    /// `(pred, sub, obj)`.
    fn remove_present(&mut self, triples: &mut [IdTriple]) {
        self.entity_sets.clear();
        let mut run: Vec<(u32, u32)> = Vec::new();
        for group in triples.chunk_by(|a, b| a.sub == b.sub) {
            let sub = group[0].sub;
            let Some(list) = self.s2po.get_mut(&sub) else {
                continue;
            };
            run.clear();
            run.extend(group.iter().map(|t| (t.pred, t.obj)));
            remove_sorted_from(list, &run);
            // A predicate the subject no longer has loses a distinct subject.
            for same in group.chunk_by(|a, b| a.pred == b.pred) {
                if range_by_first(list, same[0].pred).is_empty() {
                    if let Some(stat) = self.pred_stats.get_mut(&same[0].pred) {
                        stat.0 -= 1;
                    }
                }
            }
            if list.is_empty() {
                self.s2po.remove(&sub);
            }
        }
        triples.sort_unstable_by_key(|t| (t.obj, t.pred, t.sub));
        for group in triples.chunk_by(|a, b| a.obj == b.obj) {
            let obj = group[0].obj;
            let Some(list) = self.o2ps.get_mut(&obj) else {
                continue;
            };
            run.clear();
            run.extend(group.iter().map(|t| (t.pred, t.sub)));
            remove_sorted_from(list, &run);
            for same in group.chunk_by(|a, b| a.pred == b.pred) {
                if range_by_first(list, same[0].pred).is_empty() {
                    if let Some(stat) = self.pred_stats.get_mut(&same[0].pred) {
                        stat.1 -= 1;
                    }
                    let pred = same[0].pred;
                    forget_objects(&mut self.object_lists, &mut self.value_orders, pred);
                }
            }
            if list.is_empty() {
                self.o2ps.remove(&obj);
            }
        }
        triples.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
        for group in triples.chunk_by(|a, b| a.pred == b.pred) {
            let pred = group[0].pred;
            self.group_counts.forget(pred);
            let Some(list) = self.p2so.get_mut(&pred) else {
                continue;
            };
            run.clear();
            run.extend(group.iter().map(|t| (t.sub, t.obj)));
            remove_sorted_from(list, &run);
            if list.is_empty() {
                self.p2so.remove(&pred);
                self.pred_stats.remove(&pred);
            }
        }
        self.triple_count -= triples.len() as u64;
    }

    /// Drop now-empty adjacency entries so key-iteration stays tight.
    fn prune_empty(&mut self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) {
        if self.s2po.get(&sub).is_some_and(Vec::is_empty) {
            self.s2po.remove(&sub);
        }
        if self.o2ps.get(&obj).is_some_and(Vec::is_empty) {
            self.o2ps.remove(&obj);
        }
        if self.p2so.get(&pred).is_some_and(Vec::is_empty) {
            self.p2so.remove(&pred);
            self.pred_stats.remove(&pred);
        }
    }

    /// Recompute every predicate's distinct subject / object counts from the
    /// indexes (after a bulk load or a read).
    fn recompute_pred_stats(&mut self) {
        let mut stats: BTreeMap<PredId, (usize, usize)> = BTreeMap::new();
        for (&pred, pairs) in &self.p2so {
            if pairs.is_empty() {
                continue;
            }
            stats.insert(pred, (distinct_first(pairs) as usize, 0));
        }
        // Each object's list is sorted by predicate: one run per predicate.
        for ps in self.o2ps.values() {
            let mut last: Option<PredId> = None;
            for &(pred, _) in ps {
                if last != Some(pred) {
                    last = Some(pred);
                    if let Some(stat) = stats.get_mut(&pred) {
                        stat.1 += 1;
                    }
                }
            }
        }
        self.pred_stats = stats;
        self.object_lists = ObjectLists::default();
        self.entity_sets = EntitySets::default();
        self.group_counts = KeptGroups::default();
        self.value_orders = ValueOrders::default();
    }

    /// See [`TripleStore::bulk_load`].
    fn bulk_load(&mut self, triples: Vec<IdTriple>) {
        if self.s2po.is_empty() && self.o2ps.is_empty() && self.p2so.is_empty() {
            self.bulk_load_into_empty(triples);
            return;
        }
        for t in triples {
            let IdTriple { sub, pred, obj } = t;
            self.s2po.entry(sub).or_default().push((pred, obj));
            self.o2ps.entry(obj).or_default().push((pred, sub));
            self.p2so.entry(pred).or_default().push((sub, obj));
        }
        let mut total: u64 = 0;
        for v in self.s2po.values_mut() {
            v.sort_unstable();
            v.dedup();
            total += v.len() as u64;
        }
        for v in self.o2ps.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        for v in self.p2so.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        // `total` counts distinct triples (s2po dedup removes exact repeats).
        self.triple_count = total;
        count_bulk_load_sorted(total);
        self.recompute_pred_stats();
    }

    /// [`bulk_load`](Self::bulk_load) into an empty store: each map is built
    /// from the triples in its own order (exactly sized lists, maps built from
    /// sorted input) instead of a map lookup per triple and index. The result
    /// equals the general path's.
    ///
    /// Only the subject order is sorted for from scratch (and an input that is
    /// in it already, as an open reads it, is not sorted at all). The object
    /// order follows from that one, and the predicate lists are the subject
    /// lists dealt out by predicate, unless a sort is as good (see
    /// [`few_predicates`]). Dealing does not need the triples any more: they
    /// are freed first, so that the finished maps do not stand beside them.
    fn bulk_load_into_empty(&mut self, mut triples: Vec<IdTriple>) {
        count_bulk_load_sorted(triples.len() as u64);
        // Another store's scan has them in order, each once.
        if !triples.is_sorted_by(|a, b| spo_key(a) < spo_key(b)) {
            triples.sort_unstable_by_key(spo_key);
            triples.dedup();
        }
        self.triple_count = triples.len() as u64;
        self.s2po = group_sorted(triples.iter().map(|t| (t.sub, (t.pred, t.obj))));
        sort_spo_by_object(&mut triples);
        self.o2ps = group_sorted(triples.iter().map(|t| (t.obj, (t.pred, t.sub))));
        let pso_key = |t: &IdTriple| (t.pred, t.sub, t.obj);
        let in_order = triples.is_sorted_by_key(pso_key);
        let counts = if in_order {
            None
        } else {
            few_predicates(&triples)
        };
        match counts {
            Some(counts) => {
                drop(triples);
                self.p2so = deal_by_predicate(&self.s2po, counts);
            }
            None => {
                if !in_order {
                    triples.sort_unstable_by_key(pso_key);
                }
                self.p2so = group_sorted(triples.iter().map(|t| (t.pred, (t.sub, t.obj))));
            }
        }
        self.recompute_pred_stats();
    }
}

impl TripleStore {
    pub fn new() -> TripleStore {
        TripleStore::default()
    }

    fn from_data(data: StoreData) -> TripleStore {
        TripleStore {
            data: Arc::new(data),
            spare: OnceLock::new(),
        }
    }

    pub fn triple_count(&self) -> u64 {
        self.data.triple_count
    }

    pub fn is_empty(&self) -> bool {
        self.data.triple_count == 0
    }

    // ---- copy-on-write ----------------------------------------------------

    /// Whether this store and `other` share their indexes (one is a clone of
    /// the other, and neither was mutated since). For tests of the
    /// copy-on-write behaviour.
    #[doc(hidden)]
    pub fn shares_storage_with(&self, other: &TripleStore) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }

    /// Keep a spare copy across copy-on-write copies (see the type docs).
    /// From now on, when a mutation must copy shared indexes, the indexes it
    /// copied are kept with a journal of this store's later mutations, and
    /// the next such copy reuses them — once no clone holds them any more —
    /// by replaying the journal instead of copying every list. For a writer
    /// that publishes a clone after each small change and lets the previous
    /// clone go ([`ConcurrentDb`](crate::concurrent::ConcurrentDb)): a small
    /// change then costs O(changes), at the price of a second copy of the
    /// indexes in memory.
    ///
    /// Idempotent. It takes `&self` so that the owner of a store it can only
    /// borrow (inside a [`Database`](crate::Database)) can enable it. Clones
    /// never inherit it, and a store replaced wholesale (`CLEAR` of an
    /// in-memory database) loses it.
    #[doc(hidden)]
    pub fn keep_spare_copies(&self) {
        let _ = self.spare.get_or_init(Box::default);
    }

    /// Whether this store holds a spare copy right now (for tests).
    #[doc(hidden)]
    pub fn has_spare_copy(&self) -> bool {
        self.spare.get().is_some_and(|s| s.spare.is_some())
    }

    /// The indexes, for a mutation that changes them: copied first when
    /// they are shared (from the spare, when one can be reused).
    fn data_mut(&mut self) -> &mut StoreData {
        if Arc::get_mut(&mut self.data).is_none() {
            self.unshare();
        }
        Arc::get_mut(&mut self.data).expect("indexes unshared just now")
    }

    /// Give this store indexes of its own (they are shared now).
    fn unshare(&mut self) {
        let Some(slot) = self.spare.get_mut() else {
            self.data = Arc::new(StoreData::clone(&self.data));
            return;
        };
        if let Some(Spare {
            mut old,
            mut journal,
        }) = slot.spare.take()
        {
            if let Some(mine) = Arc::get_mut(&mut old) {
                // No clone reads the spare any more: bring it up to date.
                mine.replay(&journal);
                journal.clear();
                // It has the triples of the shared indexes now: the orders
                // that were made of those, and paid for there, are its own.
                mine.value_orders = self.data.value_orders.clone();
                let shared = std::mem::replace(&mut self.data, old);
                slot.spare = Some(Spare {
                    old: shared,
                    journal,
                });
                return;
            }
            // Still read through a clone, which frees it when it goes.
        }
        let copy = Arc::new(StoreData::clone(&self.data));
        let shared = std::mem::replace(&mut self.data, copy);
        slot.spare = Some(Spare {
            old: shared,
            journal: Vec::new(),
        });
    }

    /// Journal `change` (just applied) for the spare copy, if one is kept;
    /// drop the spare once replaying would cost about as much as a copy.
    fn journal(&mut self, change: Change) {
        let Some(slot) = self.spare.get_mut() else {
            return;
        };
        let limit = SPARE_JOURNAL_SLACK.saturating_add((self.data.triple_count / 8) as usize);
        if let Some(spare) = slot.spare.as_mut() {
            spare.journal.push(change);
            if spare.journal.len() > limit {
                slot.spare = None;
            }
        }
    }

    // ---- mutation ---------------------------------------------------------

    /// Insert a triple. Returns `false` (and changes nothing) if it already
    /// exists. Maintains all three indexes in sorted order.
    pub fn insert(&mut self, t: IdTriple) -> bool {
        // On shared indexes, checked first: a no-op never copies them.
        if Arc::get_mut(&mut self.data).is_none() && self.data.exists(t.sub, t.pred, t.obj) {
            return false;
        }
        let inserted = self.data_mut().insert(t);
        if inserted {
            self.journal(Change::Insert(t));
        }
        inserted
    }

    /// Remove a triple. Returns `false` if it was not present.
    pub fn remove(&mut self, t: IdTriple) -> bool {
        if Arc::get_mut(&mut self.data).is_none() && !self.data.exists(t.sub, t.pred, t.obj) {
            return false;
        }
        let removed = self.data_mut().remove(t);
        if removed {
            self.journal(Change::Remove(t));
        }
        removed
    }

    /// Insert each of `triples` (in any order, repeats allowed), merging
    /// the new ones into every touched list in one pass. Element `i` of the
    /// result is what [`insert`](Self::insert) of `triples[i]` returns after
    /// the inserts of `triples[..i]`, and the store ends up exactly as after
    /// them (statistics and serialized bytes included).
    ///
    /// Cost: O(b log b) to sort the batch, plus one pass over the tail of
    /// each touched list from its first new entry — where one insert per
    /// triple moves that tail once per triple. That matters when new
    /// triples land at the front of long lists: a reused low id joining a
    /// predicate's `(sub, obj)` list or a class's `(pred, sub)` list. A
    /// batch that adds nothing never copies shared indexes.
    pub fn insert_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        if let [t] = triples {
            return vec![self.insert(*t)];
        }
        let (results, mut new) = self.plan_batch(triples, false);
        if !new.is_empty() {
            self.data_mut().insert_new(&mut new);
            self.journal_many(&new, Change::Insert);
        }
        results
    }

    /// Remove each of `triples` (in any order, repeats allowed) from every
    /// touched list in one pass. Element `i` of the result is what
    /// [`remove`](Self::remove) of `triples[i]` returns after the removes of
    /// `triples[..i]`, and the store ends up exactly as after them. Cost as
    /// [`insert_many`](Self::insert_many); a batch that removes nothing
    /// never copies shared indexes.
    pub fn remove_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        if let [t] = triples {
            return vec![self.remove(*t)];
        }
        let (results, mut present) = self.plan_batch(triples, true);
        if !present.is_empty() {
            self.data_mut().remove_present(&mut present);
            self.journal_many(&present, Change::Remove);
        }
        results
    }

    /// The triples of a batch that change the store — the first occurrence
    /// of each triple whose presence in the store is `present`, sorted by
    /// `(sub, pred, obj)` — and, per input position, whether it is one.
    fn plan_batch(&self, triples: &[IdTriple], present: bool) -> (Vec<bool>, Vec<IdTriple>) {
        let mut order: Vec<(IdTriple, usize)> = triples.iter().copied().zip(0..).collect();
        order.sort_unstable_by_key(|&(t, i)| (spo_key(&t), i));
        let mut results = vec![false; triples.len()];
        let mut chosen = Vec::new();
        let mut last = None;
        for (t, i) in order {
            if last == Some(t) {
                continue;
            }
            last = Some(t);
            if self.data.exists(t.sub, t.pred, t.obj) == present {
                results[i] = true;
                chosen.push(t);
            }
        }
        (results, chosen)
    }

    /// [`journal`](Self::journal) each of `triples` as `change`.
    fn journal_many(&mut self, triples: &[IdTriple], change: fn(IdTriple) -> Change) {
        if self.spare.get().is_none() {
            return;
        }
        for &t in triples {
            self.journal(change(t));
        }
    }

    /// Bulk-load triples efficiently: push everything, then sort + de-dup each
    /// adjacency list once. Use this for initial build; ~O(n log n) vs the
    /// O(n²)-ish cost of repeated [`insert`](Self::insert).
    pub fn bulk_load(&mut self, triples: impl IntoIterator<Item = IdTriple>) {
        let triples: Vec<IdTriple> = triples.into_iter().collect();
        if triples.is_empty() {
            return;
        }
        // On shared indexes, a load that adds nothing must not copy them.
        if Arc::get_mut(&mut self.data).is_none()
            && triples
                .iter()
                .all(|t| self.data.exists(t.sub, t.pred, t.obj))
        {
            return;
        }
        self.data_mut().bulk_load(triples);
        // Not journaled: the spare (if any, also one just made) is dropped.
        if let Some(slot) = self.spare.get_mut() {
            slot.spare = None;
        }
    }

    // ---- access patterns --------------------------------------------------

    /// `s p o` — does this exact triple exist?
    pub fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        self.data.exists(sub, pred, obj)
    }

    /// `s ? ?` — all `(pred, obj)` pairs for a subject.
    pub fn po_by_s(&self, sub: EntityLiteralId) -> &[(PredId, EntityLiteralId)] {
        self.data.s2po.get(&sub).map_or(&[], Vec::as_slice)
    }

    /// `s p ?` — objects of `(sub, pred)`.
    pub fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        match self.data.s2po.get(&sub) {
            Some(v) => range_by_first(v, pred).iter().map(|&(_, o)| o).collect(),
            None => Vec::new(),
        }
    }

    /// `s ? o` — predicates linking a given subject to a given object (so2p).
    pub fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        match self.data.s2po.get(&sub) {
            Some(v) => {
                let mut ps: Vec<PredId> = v
                    .iter()
                    .filter(|&&(_, o)| o == obj)
                    .map(|&(p, _)| p)
                    .collect();
                ps.dedup();
                ps
            }
            None => Vec::new(),
        }
    }

    /// `? ? o` — all `(pred, sub)` pairs for an object.
    pub fn ps_by_o(&self, obj: EntityLiteralId) -> &[(PredId, EntityLiteralId)] {
        self.data.o2ps.get(&obj).map_or(&[], Vec::as_slice)
    }

    /// `? p o` — subjects of `(pred, obj)`.
    pub fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        match self.data.o2ps.get(&obj) {
            Some(v) => range_by_first(v, pred).iter().map(|&(_, s)| s).collect(),
            None => Vec::new(),
        }
    }

    /// `? p ?` — all `(sub, obj)` pairs for a predicate.
    pub fn so_by_p(&self, pred: PredId) -> &[(EntityLiteralId, EntityLiteralId)] {
        self.data.p2so.get(&pred).map_or(&[], Vec::as_slice)
    }

    /// Distinct subjects appearing with this predicate.
    pub fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        let mut subs: Vec<EntityLiteralId> = self.so_by_p(pred).iter().map(|&(s, _)| s).collect();
        subs.dedup(); // already sorted by (s, o)
        subs
    }

    /// Distinct objects appearing with this predicate, ascending. The list
    /// of a predicate with few objects for its triples is remembered until
    /// it changes.
    pub fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        let pairs = self.so_by_p(pred);
        let keep = ObjectLists::keeps(pairs.len(), self.pred_distinct_obj(pred));
        if keep {
            if let Some(list) = self.data.object_lists.get(pred) {
                return list.to_vec();
            }
        }
        let sort = |objs: &mut Vec<EntityLiteralId>| {
            objs.sort_unstable();
            objs.dedup();
        };
        if !keep {
            let mut objs: Vec<EntityLiteralId> = pairs.iter().map(|&(_, o)| o).collect();
            sort(&mut objs);
            return objs;
        }
        // Few objects: sorted a part of the predicate at a time, which holds
        // on to few of its entries.
        let mut objs = Vec::new();
        for part in pairs.chunks(OBJECT_LIST_IDS) {
            objs.extend(part.iter().map(|&(_, o)| o));
            sort(&mut objs);
        }
        self.data.object_lists.put(pred, &objs);
        objs
    }

    /// In + out degree of an entity (as subject or object).
    pub fn degree(&self, id: EntityLiteralId) -> usize {
        self.out_degree(id) + self.in_degree(id)
    }
    /// Out degree: number of triples where `id` is the subject.
    pub fn out_degree(&self, id: EntityLiteralId) -> usize {
        self.data.s2po.get(&id).map_or(0, Vec::len)
    }
    /// In degree: number of triples where `id` is the object.
    pub fn in_degree(&self, id: EntityLiteralId) -> usize {
        self.data.o2ps.get(&id).map_or(0, Vec::len)
    }

    /// `? ? ?` — iterate every triple (driven by the predicate index).
    pub fn iter_all(&self) -> impl Iterator<Item = IdTriple> + '_ {
        self.data.p2so.iter().flat_map(|(&pred, pairs)| {
            pairs
                .iter()
                .map(move |&(sub, obj)| IdTriple::new(sub, pred, obj))
        })
    }

    /// Visit every entity — each subject, and each object that is an entity
    /// (not a literal) — in ascending id order, with its outgoing `(p, o)` and
    /// incoming `(p, s)` lists (either may be empty). The VS-tree signs
    /// entities from exactly these lists; this walks both maps once, without
    /// a lookup or a copy per entity.
    pub fn for_each_entity_adjacency(
        &self,
        mut f: impl FnMut(EntityLiteralId, &[(PredId, EntityLiteralId)], &[(PredId, EntityLiteralId)]),
    ) {
        let mut outs = self.data.s2po.iter().peekable();
        let mut ins = self
            .data
            .o2ps
            .iter()
            .filter(|(&o, _)| crate::model::id::is_entity_id(o))
            .peekable();
        loop {
            match (outs.peek(), ins.peek()) {
                (None, None) => break,
                (Some(&(&s, out)), None) => {
                    f(s, out, &[]);
                    outs.next();
                }
                (None, Some(&(&o, inn))) => {
                    f(o, &[], inn);
                    ins.next();
                }
                (Some(&(&s, out)), Some(&(&o, inn))) => match s.cmp(&o) {
                    std::cmp::Ordering::Less => {
                        f(s, out, &[]);
                        outs.next();
                    }
                    std::cmp::Ordering::Greater => {
                        f(o, &[], inn);
                        ins.next();
                    }
                    std::cmp::Ordering::Equal => {
                        f(s, out, inn);
                        outs.next();
                        ins.next();
                    }
                },
            }
        }
    }

    /// All predicate ids that occur in the store (sorted).
    pub fn predicates(&self) -> impl Iterator<Item = PredId> + '_ {
        self.data.p2so.keys().copied()
    }

    /// All ids that appear as a subject (always entities), sorted.
    pub fn subject_keys(&self) -> impl Iterator<Item = EntityLiteralId> + '_ {
        self.data.s2po.keys().copied()
    }

    /// All ids that appear as an object (entities or literals), sorted.
    pub fn object_keys(&self) -> impl Iterator<Item = EntityLiteralId> + '_ {
        self.data.o2ps.keys().copied()
    }

    // ---- statistics (for the cost-based optimizer) -----------------------

    /// Number of distinct subject keys (≈ distinct entities used as subjects).
    pub fn distinct_subjects(&self) -> usize {
        self.data.s2po.len()
    }

    /// Number of distinct object keys.
    pub fn distinct_objects(&self) -> usize {
        self.data.o2ps.len()
    }

    /// Number of distinct predicates present.
    pub fn num_predicates(&self) -> usize {
        self.data.p2so.len()
    }

    /// Number of triples with predicate `p` (gStore: `pre2num`).
    pub fn pred_card(&self, pred: PredId) -> usize {
        self.so_by_p(pred).len()
    }

    /// Distinct subjects appearing with predicate `p` (gStore: `pre2sub`),
    /// from the maintained statistics: O(log P).
    pub fn pred_distinct_subj(&self, pred: PredId) -> usize {
        self.data
            .pred_stats
            .get(&pred)
            .map_or(0, |&(subjects, _)| subjects)
    }

    /// Distinct objects appearing with predicate `p` (gStore: `pre2obj`),
    /// from the maintained statistics: O(log P).
    pub fn pred_distinct_obj(&self, pred: PredId) -> usize {
        self.data
            .pred_stats
            .get(&pred)
            .map_or(0, |&(_, objects)| objects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build the classic gStore `small.nt` shape (subset) in id-space.
    /// root(0) -name-> "Bookug"(L0); root -contain-> node0..node4 (1..5)
    fn sample() -> TripleStore {
        // preds: name=0, contain=1, own=2
        let triples = vec![
            IdTriple::new(0, 0, 2_000_000_000), // root name "Bookug"
            IdTriple::new(0, 1, 1),             // root contain node0
            IdTriple::new(0, 1, 2),             // root contain node1
            IdTriple::new(0, 1, 3),             // root contain node2
            IdTriple::new(2, 2, 10),            // node1 own point0
            IdTriple::new(2, 2, 11),            // node1 own point1
            IdTriple::new(3, 2, 12),            // node2 own point2
        ];
        let mut s = TripleStore::new();
        s.bulk_load(triples);
        s
    }

    #[test]
    fn bulk_load_counts_distinct_triples() {
        let s = sample();
        assert_eq!(s.triple_count(), 7);
    }

    /// One generic function drives a backend's *write* face ([`MutableStore`])
    /// and *read* face ([`TripleSource`]) without naming a concrete type: a
    /// compile-time check of the seam, on `TripleStore`. The conformance of
    /// every backend — the in-memory and on-disk stores, `Backend`, the
    /// overlay view, `ShardedStore` and `RocksStore` — to the model, the
    /// ordering contract and contract C1 is checked by one generic suite,
    /// `tests/storage_backend_conformance.rs` (review design#17).
    #[test]
    fn storage_backend_seam_is_generic() {
        fn exercise<B: StorageBackend>(b: &mut B) {
            b.bulk_load(vec![IdTriple::new(1, 2, 3), IdTriple::new(1, 2, 4)]);
            assert!(b.insert(IdTriple::new(1, 2, 5))); // write via MutableStore
            assert!(!b.insert(IdTriple::new(1, 2, 5))); // duplicate
            assert!(b.exists(1, 2, 5)); // read via TripleSource
            assert_eq!(b.o_by_sp(1, 2).len(), 3);
            assert!(b.remove(IdTriple::new(1, 2, 5)));
            assert_eq!(b.triple_count(), 2);
        }
        let mut s = TripleStore::new();
        exercise(&mut s);
    }

    #[test]
    fn exists_checks_exact_spo() {
        let s = sample();
        assert!(s.exists(0, 1, 1));
        assert!(!s.exists(0, 1, 9));
        assert!(!s.exists(9, 9, 9));
    }

    #[test]
    fn s_pattern_returns_all_po() {
        let s = sample();
        let po = s.po_by_s(0);
        // root: name->L0, contain->1, contain->2, contain->3 (sorted by pred,obj)
        assert_eq!(po, &[(0, 2_000_000_000), (1, 1), (1, 2), (1, 3)]);
    }

    #[test]
    fn sp_pattern_returns_objects() {
        let s = sample();
        let mut objs = s.o_by_sp(0, 1); // root contain ?
        objs.sort_unstable();
        assert_eq!(objs, vec![1, 2, 3]);
        assert_eq!(s.o_by_sp(0, 0), vec![2_000_000_000]); // root name ?
        assert!(s.o_by_sp(0, 99).is_empty());
    }

    #[test]
    fn po_pattern_returns_subjects() {
        let s = sample();
        // who 'contain' node1(=2)? root(=0)
        assert_eq!(s.s_by_po(1, 2), vec![0]);
        // who own point0(=10)? node1(=2)
        assert_eq!(s.s_by_po(2, 10), vec![2]);
        assert!(s.s_by_po(2, 999).is_empty());
    }

    #[test]
    fn so_pattern_returns_predicates() {
        let s = sample();
        assert_eq!(s.p_by_so(0, 1), vec![1]); // root -> node0 via contain
        assert!(s.p_by_so(0, 999).is_empty());
    }

    #[test]
    fn p_pattern_returns_so_pairs() {
        let s = sample();
        let so = s.so_by_p(2); // 'own'
        assert_eq!(so, &[(2, 10), (2, 11), (3, 12)]);
        assert_eq!(s.subs_by_p(2), vec![2, 3]);
        assert_eq!(s.objs_by_p(2), vec![10, 11, 12]);
    }

    #[test]
    fn o_pattern_returns_ps_pairs() {
        let s = sample();
        // object node0(=1): (contain=1, root=0)
        assert_eq!(s.ps_by_o(1), &[(1, 0)]);
    }

    /// The remembered lists of distinct objects are the lists of the store
    /// they are asked of: through inserts, removes and batches that add or
    /// drop an object, in copies made before and after them.
    #[test]
    fn remembered_object_lists_follow_every_change() {
        let lists = |s: &TripleStore| s.data.object_lists.0.lock().unwrap().lists.len();
        let fresh = |s: &TripleStore, p: PredId| {
            let mut objs: Vec<u32> = s.so_by_p(p).iter().map(|x| x.1).collect();
            objs.sort_unstable();
            objs.dedup();
            objs
        };
        let mut s = TripleStore::new();
        s.bulk_load((0..90_000).map(|i| {
            // Predicate 1 has 60 objects, 2 has 20,000, 3 is small.
            match i % 9 {
                0..=5 => IdTriple::new(i, 1, 3 * (i % 60)),
                8 if i < 900 => IdTriple::new(i, 3, 5),
                _ => IdTriple::new(i, 2, i % 20_000),
            }
        }));
        let before = s.clone();
        for p in 0..4 {
            assert_eq!(s.objs_by_p(p), fresh(&s, p));
        }
        assert_eq!(lists(&s), 1, "few objects for many triples");
        // A copy shares the lists; a budget that does not pay for reading the
        // predicate does for a remembered list.
        assert_eq!(lists(&s.clone()), 1);
        let within =
            |s: &TripleStore, max, budget| TripleSource::objs_by_p_within(s, 1, max, budget);
        assert_eq!(within(&s, 60, 60), Some(fresh(&s, 1)));
        assert_eq!(within(&s, 59, u64::MAX), None);
        assert_eq!(within(&s, 60, 59), None);

        let mut asked = 0;
        let mut check = |s: &TripleStore, kept: bool, what: &str| {
            assert_eq!(lists(s), usize::from(kept), "{what}");
            assert_eq!(s.objs_by_p(1), fresh(s, 1), "{what}");
            assert_eq!(lists(s), 1, "{what}: listed again");
            asked += 1;
        };
        // A triple with a known object leaves the list, a new object does not.
        assert!(s.insert(IdTriple::new(1_000_000, 1, 3)));
        check(&s, true, "insert, known object");
        assert!(s.insert(IdTriple::new(1_000_000, 1, 4)));
        check(&s, false, "insert, new object");
        let with_4 = s.clone();
        assert!(s.remove(IdTriple::new(1_000_000, 1, 3)));
        check(&s, true, "remove, object left");
        assert!(s.remove(IdTriple::new(1_000_000, 1, 4)));
        check(&s, false, "remove, last of its object");
        // One object swapped for another: as many as before.
        let swap = [IdTriple::new(7, 1, 1), IdTriple::new(8, 1, 1)];
        assert_eq!(MutableStore::insert_many(&mut s, &swap), [true, true]);
        check(&s, false, "batch, new object");
        assert_eq!(MutableStore::remove_many(&mut s, &swap), [true, true]);
        check(&s, false, "batch, last of its object");
        s.bulk_load([IdTriple::new(9, 1, 2)]);
        check(&s, false, "bulk load");
        assert_eq!(asked, 7);
        // Other predicates' changes leave it alone.
        assert!(s.insert(IdTriple::new(9, 2, 7_000_000)));
        assert_eq!(lists(&s), 1);

        // The copies have the lists of the stores they were copied from.
        assert!(with_4.objs_by_p(1).contains(&4));
        assert!(!before.objs_by_p(1).contains(&4) && !before.objs_by_p(1).contains(&2));
        assert_eq!(before.objs_by_p(1), fresh(&before, 1));
    }

    /// What the remembered lists take is bounded, and a poisoned lock means
    /// none, not a panic.
    #[test]
    fn remembered_object_lists_are_bounded() {
        let mut lists = ObjectLists::default();
        let ids: Vec<u32> = (0..OBJECT_LIST_IDS as u32).collect();
        let cost = ObjectLists::cost(ids.len());
        for p in 0..200 {
            lists.put(p, &ids);
            let inner = lists.0.lock().unwrap();
            assert!(inner.bytes <= OBJECT_LISTS_BYTES);
            assert_eq!(inner.bytes, inner.lists.len() * cost);
            assert!(inner.lists.contains_key(&p));
        }
        lists.put(199, &ids);
        lists.forget(199);
        lists.forget(1_000);
        let left = lists.0.lock().unwrap().lists.len();
        assert_eq!(lists.0.lock().unwrap().bytes, left * cost);
        assert!(lists.get(199).is_none() && lists.get(198).is_some());

        let poisoned = Arc::new(lists);
        let other = Arc::clone(&poisoned);
        let _ = std::thread::spawn(move || {
            let _held = other.0.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert!(poisoned.0.is_poisoned());
        assert!(poisoned.get(198).is_none());
        poisoned.put(7, &ids);
        assert!(poisoned.get(7).is_none());
        let copy = ObjectLists::clone(&poisoned);
        assert!(copy.get(198).is_none());
        copy.put(7, &ids);
        assert!(copy.get(7).is_some());
    }

    /// The sets of entities with some predicate bits are those of the store
    /// they are asked of: whatever changes it drops them, in it alone.
    #[test]
    fn remembered_entity_sets_follow_every_change() {
        let bits = |p: PredId| {
            let mut bits = Signature::new();
            bits.encode_query_edge(Some(p), None, crate::signature::EdgeDir::Out);
            bits
        };
        // The subjects of `p`, and whether they were listed again.
        let ask = |s: &TripleStore, p: PredId| {
            let mut made = false;
            let set = s.listed_entities(&bits(p), &mut || {
                made = true;
                s.subs_by_p(p)
            });
            assert_eq!(*set, s.subs_by_p(p));
            made
        };
        let mut s = TripleStore::new();
        s.bulk_load((0..100).map(|i| IdTriple::new(i, i % 3, 7)));
        assert!(ask(&s, 1) && ask(&s, 2) && !ask(&s, 1) && !ask(&s, 2));
        assert!(ask(&s, 9) && !ask(&s, 9), "an empty set as well");
        let before = s.clone();
        let many = [IdTriple::new(500, 1, 8), IdTriple::new(501, 1, 8)];
        type Change<'a> = &'a dyn Fn(&mut TripleStore);
        let changes: [(&str, Change<'_>); 5] = [
            ("insert", &|s| assert!(s.insert(IdTriple::new(400, 1, 8)))),
            ("remove", &|s| assert!(s.remove(IdTriple::new(400, 1, 8)))),
            ("insert many", &|s| {
                assert_eq!(s.insert_many(&many), [true, true]);
            }),
            ("remove many", &|s| {
                assert_eq!(s.remove_many(&many), [true, true]);
            }),
            ("bulk load", &|s| s.bulk_load([IdTriple::new(600, 1, 8)])),
        ];
        for (what, change) in changes {
            change(&mut s);
            assert!(ask(&s, 1), "{what}");
            assert!(!ask(&s, 1), "{what}: remembered again");
        }
        assert!(!s.insert(IdTriple::new(600, 1, 8)));
        assert!(!ask(&s, 1), "nothing changed");
        assert!(!ask(&before, 1), "the copy has its own");
    }

    #[test]
    fn remembered_entity_sets_are_bounded() {
        let sets = EntitySets::default();
        let bits = |p: PredId| {
            let mut bits = Signature::new();
            bits.encode_query_edge(Some(p % 10), None, crate::signature::EdgeDir::Out);
            bits.encode_query_edge(Some(p / 10), None, crate::signature::EdgeDir::In);
            bits
        };
        let set = Arc::new(vec![1u32; 1 << 21]);
        for p in 0..100 {
            sets.put(&bits(p), &set);
            assert!(sets.get(&bits(p)).is_some());
            let inner = sets.0.lock().unwrap();
            assert!(inner.bytes <= ENTITY_SETS_BYTES);
            assert_eq!(
                inner.bytes,
                inner.sets.len() * EntitySets::cost(set.capacity())
            );
        }
        // One that is too long is not kept, and the others stay.
        let left = sets.0.lock().unwrap().sets.len();
        sets.put(&bits(5), &Arc::new(vec![1u32; 1 << 23]));
        assert!(sets.get(&bits(5)).is_none());
        assert_eq!(sets.0.lock().unwrap().sets.len(), left);
    }

    /// The groups' sizes are those of the store they are asked of: a change
    /// of the predicate drops its summary, whichever way it is made, in this
    /// store alone; a change of another predicate leaves it.
    #[test]
    fn kept_group_counts_follow_every_change() {
        use group_counts::Group;

        // The number of `p`'s triples and groups by `side` by its summary,
        // which must be right, and whether it had to be made.
        let ask = |s: &TripleStore, p: PredId, side: GroupSide| {
            let mut made = false;
            let mut sizes: BTreeMap<u32, u32> = BTreeMap::new();
            for &(sub, obj) in s.so_by_p(p) {
                let key = if side == GroupSide::Subject { sub } else { obj };
                *sizes.entry(key).or_default() += 1;
            }
            let counts = s.group_counts(p, side, false, &mut || {
                made = true;
                let group = |(&key, &n): (&u32, &u32)| Group { first: 0, key, n };
                let groups: Vec<Group> = sizes.iter().map(group).collect();
                GroupCounts::of(&groups, false, &|| false)
            });
            let mut want: BTreeMap<u32, u32> = BTreeMap::new();
            for &n in sizes.values() {
                *want.entry(n).or_default() += 1;
            }
            let counts = counts.unwrap();
            let got = counts.classes().iter().map(|c| (c.size, c.groups));
            assert_eq!(got.collect::<BTreeMap<_, _>>(), want);
            made
        };
        let both = |s: &TripleStore, p: PredId| {
            [GroupSide::Subject, GroupSide::Object].map(|side| ask(s, p, side))
        };
        let mut s = TripleStore::new();
        // Predicates 1 and 2 are long enough, 3 is not.
        s.bulk_load((0..6100).map(|i| match i {
            0..6000 => IdTriple::new(i % 700, 1 + i % 2, i % 1300),
            _ => IdTriple::new(i, 3, 5),
        }));
        for p in [1, 2] {
            assert_eq!((both(&s, p), both(&s, p)), ([true; 2], [false; 2]));
        }
        assert_eq!((both(&s, 3), both(&s, 3)), ([true; 2], [true; 2]));
        let before = s.clone();
        let many = [IdTriple::new(8000, 1, 8), IdTriple::new(8001, 1, 8)];
        type Change<'a> = &'a dyn Fn(&mut TripleStore);
        // The first two change neither the number of subjects nor of objects.
        let changes: [(&str, Change<'_>); 6] = [
            ("insert", &|s| assert!(s.insert(IdTriple::new(0, 1, 8)))),
            ("remove", &|s| assert!(s.remove(IdTriple::new(0, 1, 8)))),
            ("insert many", &|s| {
                assert_eq!(s.insert_many(&many), [true, true]);
            }),
            ("remove many", &|s| {
                assert_eq!(s.remove_many(&many), [true, true]);
            }),
            ("a predicate goes", &|s| {
                let all: Vec<IdTriple> = s.iter_all().filter(|t| t.pred == 1).collect();
                assert_eq!(s.remove_many(&all), vec![true; all.len()]);
                assert_eq!(s.insert_many(&all), vec![true; all.len()]);
            }),
            ("bulk load", &|s| s.bulk_load([IdTriple::new(8002, 1, 8)])),
        ];
        // The first four in the store itself; then in a copy, as another one
        // is published before each, and in a spare one they are replayed in.
        for (n, i) in [0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 4, 5]
            .into_iter()
            .enumerate()
        {
            if n == 4 {
                s.keep_spare_copies();
            }
            let published = (n >= 4).then(|| s.clone());
            let (what, change) = changes[i];
            change(&mut s);
            assert_eq!(s.has_spare_copy(), n >= 4 && i < 4, "{what}");
            assert_eq!(both(&s, 1), [true; 2], "{what}");
            assert_eq!(both(&s, 1), [false; 2], "{what}: kept again");
            if let Some(published) = published {
                assert_eq!(both(&published, 1), [false; 2], "{what}: the copy's");
            }
            assert_eq!(both(&s, 2), [what == "bulk load"; 2], "{what}: the other's");
        }
        assert!(!s.insert(IdTriple::new(8002, 1, 8)));
        assert_eq!(both(&s, 1), [false; 2], "nothing changed");
        assert_eq!(
            (both(&before, 1), both(&before, 2)),
            ([false; 2], [false; 2])
        );
        // Neither written nor read.
        let read: TripleStore = bincode::deserialize(&bincode::serialize(&s).unwrap()).unwrap();
        assert_eq!(both(&read, 1), [true; 2]);
    }

    /// An order of values goes with the first change of the distinct objects of
    /// its predicate, whichever way they change, in this store alone: the ids
    /// of new values are not in it, and one that is may stand for another value
    /// later. Other changes leave it.
    #[test]
    fn kept_value_orders_follow_every_change() {
        let put = |s: &TripleStore, p: PredId| {
            let kept = s.value_order(p).unwrap();
            let ids = kept.objects();
            let tied = vec![0; ids.len().div_ceil(64)];
            kept.put(&Arc::new(ValueOrder::new(ids, tied)), 1);
        };
        // Whether there is one, which must have the objects of `p`.
        let kept = |s: &TripleStore, p: PredId| {
            let order = s.value_order(p).unwrap().get();
            if let Some(order) = &order {
                assert_eq!(order.ids(), s.objs_by_p(p));
            }
            order.is_some()
        };
        let mut s = TripleStore::new();
        s.bulk_load((0..90).map(|i| IdTriple::new(i, 1 + i % 2, i % 10)));
        for p in [1, 2] {
            assert!(!kept(&s, p));
            put(&s, p);
            assert!(kept(&s, p));
        }
        let before = s.clone();
        type Change<'a> = &'a dyn Fn(&mut TripleStore);
        let t = |sub: u32, obj: u32| IdTriple::new(sub, 1, obj);
        let changes: [(&str, bool, Change<'_>); 9] = [
            ("insert, old value", true, &|s| assert!(s.insert(t(500, 2)))),
            ("remove, value left", true, &|s| {
                assert!(s.remove(t(500, 2)));
            }),
            ("insert, new value", false, &|s| {
                assert!(s.insert(t(500, 77)));
            }),
            ("remove, last one", false, &|s| {
                assert!(s.remove(t(500, 77)));
            }),
            ("insert many, old values", true, &|s| {
                assert_eq!(s.insert_many(&[t(501, 2), t(501, 4)]), [true; 2]);
            }),
            ("remove many, values left", true, &|s| {
                assert_eq!(s.remove_many(&[t(501, 2), t(501, 4)]), [true; 2]);
            }),
            ("insert many, a new value", false, &|s| {
                assert_eq!(s.insert_many(&[t(502, 2), t(502, 78)]), [true; 2]);
            }),
            ("remove many, a last one", false, &|s| {
                assert_eq!(s.remove_many(&[t(502, 2), t(502, 78)]), [true; 2]);
            }),
            ("bulk load", false, &|s| s.bulk_load([t(503, 2)])),
        ];
        // The first eight in the store itself; then in a copy, as another one is
        // published before each, and in a spare one they are replayed in.
        for (n, i) in (0..8).chain(0..9).enumerate() {
            if n == 8 {
                s.keep_spare_copies();
            }
            let published = (n >= 8).then(|| s.clone());
            let (what, stays, change) = changes[i];
            change(&mut s);
            assert_eq!(kept(&s, 1), stays, "{what}");
            assert_eq!(kept(&s, 2), what != "bulk load", "{what}: the other's");
            put(&s, 1);
            assert!(kept(&s, 1));
            if let Some(published) = published {
                assert!(kept(&published, 1), "{what}: the copy's");
            }
        }
        assert!(kept(&before, 1) && kept(&before, 2));
        // Neither written nor read.
        let read: TripleStore = bincode::deserialize(&bincode::serialize(&s).unwrap()).unwrap();
        assert!(!kept(&read, 1));
    }

    #[test]
    fn insert_then_remove_is_symmetric() {
        let mut s = sample();
        let before = s.triple_count();
        assert!(s.insert(IdTriple::new(5, 2, 99)));
        assert!(!s.insert(IdTriple::new(5, 2, 99))); // dup rejected
        assert_eq!(s.triple_count(), before + 1);
        assert!(s.exists(5, 2, 99));
        assert!(s.remove(IdTriple::new(5, 2, 99)));
        assert!(!s.remove(IdTriple::new(5, 2, 99))); // already gone
        assert_eq!(s.triple_count(), before);
        assert!(!s.exists(5, 2, 99));
    }

    #[test]
    fn remove_prunes_all_indexes() {
        let mut s = TripleStore::new();
        s.insert(IdTriple::new(7, 3, 8));
        assert!(s.remove(IdTriple::new(7, 3, 8)));
        assert!(s.po_by_s(7).is_empty());
        assert!(s.ps_by_o(8).is_empty());
        assert!(s.so_by_p(3).is_empty());
        assert_eq!(s.triple_count(), 0);
    }

    #[test]
    fn iter_all_yields_every_triple_once() {
        let s = sample();
        let mut all: Vec<IdTriple> = s.iter_all().collect();
        all.sort();
        assert_eq!(all.len(), 7);
        assert!(all.contains(&IdTriple::new(0, 1, 1)));
        assert!(all.contains(&IdTriple::new(3, 2, 12)));
    }

    /// The statistics and bulk-load paths the store keeps are exact: for
    /// random data under inserts, removes and bulk loads, the maintained
    /// per-predicate counts equal a brute-force count, the fast bulk load into
    /// an empty store equals the general path, and `store.bin` holds exactly
    /// the four index fields (the form derived before the statistics).
    #[test]
    fn statistics_bulk_load_and_bytes_stay_exact() {
        #[derive(Serialize)]
        struct Mirror<'a> {
            s2po: &'a AdjMap<EntityLiteralId>,
            o2ps: &'a AdjMap<EntityLiteralId>,
            p2so: &'a AdjMap<PredId>,
            triple_count: u64,
        }
        fn brute(s: &TripleStore, p: PredId) -> (usize, usize) {
            let pairs = s.so_by_p(p);
            let mut subs: Vec<u32> = pairs.iter().map(|&(a, _)| a).collect();
            let mut objs: Vec<u32> = pairs.iter().map(|&(_, b)| b).collect();
            subs.sort_unstable();
            subs.dedup();
            objs.sort_unstable();
            objs.dedup();
            (subs.len(), objs.len())
        }
        fn check(s: &TripleStore) {
            for p in 0..9u32 {
                assert_eq!(
                    (s.pred_distinct_subj(p), s.pred_distinct_obj(p)),
                    brute(s, p)
                );
            }
            let mut fresh = StoreData::clone(&s.data);
            fresh.recompute_pred_stats();
            assert_eq!(fresh.pred_stats, s.data.pred_stats);
            let bytes = bincode::serialize(s).unwrap();
            let mirror = Mirror {
                s2po: &s.data.s2po,
                o2ps: &s.data.o2ps,
                p2so: &s.data.p2so,
                triple_count: s.data.triple_count,
            };
            assert_eq!(bytes, bincode::serialize(&mirror).unwrap());
            let back: TripleStore = bincode::deserialize(&bytes).unwrap();
            assert_eq!(back.data.pred_stats, s.data.pred_stats);
            assert_eq!(bincode::serialize(&back).unwrap(), bytes);
        }
        let mut seed = 99u64;
        let mut next = move |n: u32| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) % u64::from(n)) as u32
        };
        let mut batch = || -> Vec<IdTriple> {
            (0..600)
                .map(|_| IdTriple::new(next(50), next(8), next(70)))
                .collect()
        };
        let first = batch();
        let mut fast = TripleStore::new();
        fast.bulk_load(first.clone());
        let mut general = TripleStore::new();
        general.insert(first[0]); // non-empty: the general path
        general.bulk_load(first.clone());
        assert_eq!(
            bincode::serialize(&fast).unwrap(),
            bincode::serialize(&general).unwrap()
        );
        assert_eq!(fast.data.pred_stats, general.data.pred_stats);
        check(&fast);
        let mut store = fast;
        for round in 0..5 {
            for t in batch() {
                if round % 2 == 0 {
                    store.insert(t);
                } else {
                    store.remove(t);
                }
            }
            check(&store);
            store.bulk_load(batch());
            check(&store);
        }
        for t in store.iter_all().collect::<Vec<_>>() {
            store.remove(t);
        }
        assert!(store.data.pred_stats.is_empty());
        check(&store);
    }

    /// A bulk load into an empty store against maps filled triple by triple:
    /// sizes on both sides of the radix sort's bound, duplicates, input in
    /// order and not, object ids of both spaces (which differ in every digit
    /// of the sort), few and many predicates for the triples, and a few with
    /// ids so large that a counter for every smaller one could not be
    /// allocated.
    #[test]
    fn a_bulk_load_builds_the_maps_of_single_inserts() {
        fn check(triples: Vec<IdTriple>, what: &str) {
            let mut want: [AdjMap<u32>; 3] = Default::default();
            for t in &triples {
                for (map, key, pair) in [
                    (0, t.sub, (t.pred, t.obj)),
                    (1, t.obj, (t.pred, t.sub)),
                    (2, t.pred, (t.sub, t.obj)),
                ] {
                    want[map].entry(key).or_default().push(pair);
                }
            }
            for list in want.iter_mut().flat_map(BTreeMap::values_mut) {
                list.sort_unstable();
                list.dedup();
            }
            let (before, len) = (bulk_load_sorted(), triples.len() as u64);
            let mut store = TripleStore::new();
            store.bulk_load(triples);
            assert_eq!(bulk_load_sorted() - before, len);
            let distinct: usize = want[0].values().map(Vec::len).sum();
            assert_eq!(store.triple_count(), distinct as u64, "{what}");
            assert!(store.data.s2po == want[0], "{what}: by subject");
            assert!(store.data.o2ps == want[1], "{what}: by object");
            assert!(store.data.p2so == want[2], "{what}: by predicate");
        }
        let mut seed = 5u64;
        let mut next = move |n: u32| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) % u64::from(n)) as u32
        };
        for n in [0, 1, 2, 40, 8191, 8192, 30_000] {
            for (preds, largest) in [(1, 0), (6, 6), (3000, 3000), (4, 1_999_999_999)] {
                for sorted in [false, true] {
                    let mut triples: Vec<IdTriple> = (0..n)
                        .map(|_| {
                            let obj = match next(3) {
                                0 => next(5000),
                                1 => crate::model::id::LITERAL_FIRST_ID + next(5000),
                                _ => next(20),
                            };
                            let pred = next(preds);
                            let pred = if pred == 0 { largest } else { pred };
                            IdTriple::new(next(3000), pred, obj)
                        })
                        .collect();
                    if sorted {
                        triples.sort_unstable_by_key(spo_key);
                    }
                    check(
                        triples,
                        &format!("{n} triples, {preds} predicates to {largest}"),
                    );
                }
            }
            // In the order of every index at once, and against that of the
            // object index.
            let ascending = |i| IdTriple::new(i, i / 100, i + 7);
            check(
                (0..n).map(ascending).collect(),
                &format!("{n} ascending triples"),
            );
            let descending = |i| IdTriple::new(i, i / 100, n - i);
            check(
                (0..n).map(descending).collect(),
                &format!("{n} triples of descending objects"),
            );
        }
    }

    /// The predicate lists are dealt out, with a counter per predicate id,
    /// only when the ids are few beside the triples: neither a small graph
    /// with large ids nor a predicate for every few triples pays for counters.
    #[test]
    fn predicate_counters_are_few_beside_the_triples() {
        let ids = |n: u32, id: fn(u32) -> u32| -> Option<usize> {
            let triples: Vec<IdTriple> = (0..n).map(|i| IdTriple::new(i, id(i), i)).collect();
            let counts = few_predicates(&triples)?;
            for (p, &count) in (0..).zip(&counts) {
                assert_eq!(count, (0..n).filter(|&i| id(i) == p).count(), "{p}");
            }
            Some(counts.len())
        };
        assert_eq!(ids(0, |_| 0), None);
        assert_eq!(ids(15, |_| 0), None);
        assert_eq!(ids(16, |_| 0), Some(1));
        assert_eq!(ids(1600, |i| i % 100), Some(100));
        assert_eq!(ids(1605, |i| 9 + i % 7 * (i % 13)), Some(82));
        assert_eq!(ids(1600, |i| i % 101), None);
        assert_eq!(ids(1600, |i| i), None);
        assert_eq!(ids(5000, |_| 1_999_999_999), None);
    }

    #[test]
    fn degrees_count_in_and_out() {
        let s = sample();
        assert_eq!(s.out_degree(0), 4); // root has 4 outgoing
        assert_eq!(s.in_degree(0), 0);
        assert_eq!(s.in_degree(1), 1); // node0 is object once
        assert_eq!(s.degree(2), 2 + 1); // node1: 2 out (own), 1 in (contain)
    }

    /// The one-pass merge and removal against a sorted set, for every split
    /// of a small universe into "in the list" and "in the run".
    #[test]
    fn merge_and_one_pass_removal_equal_a_sorted_set() {
        let universe: Vec<(u32, u32)> = (0..9).map(|i| (i / 3, i % 3)).collect();
        for mask in 0u32..(1 << universe.len()) {
            for run_mask in [mask, !mask, 0b1_0101_0101, 0b0_1111_0000] {
                let list: Vec<(u32, u32)> = (0..universe.len())
                    .filter(|&i| mask & (1 << i) != 0)
                    .map(|i| universe[i])
                    .collect();
                let run: Vec<(u32, u32)> = (0..universe.len())
                    .filter(|&i| run_mask & (1 << i) != 0 && mask & (1 << i) == 0)
                    .map(|i| universe[i])
                    .collect();
                let mut merged = list.clone();
                merge_sorted_into(&mut merged, &run);
                let mut expected: Vec<(u32, u32)> = list.iter().chain(&run).copied().collect();
                expected.sort_unstable();
                assert_eq!(merged, expected, "merge of {run:?} into {list:?}");
                // Removing what was merged gives the list back; removing
                // part of the list leaves the rest.
                remove_sorted_from(&mut merged, &run);
                assert_eq!(merged, list, "removal of {run:?}");
                let gone: Vec<(u32, u32)> = list.iter().copied().step_by(2).collect();
                let mut rest = list.clone();
                remove_sorted_from(&mut rest, &gone);
                let kept: Vec<(u32, u32)> = list.iter().copied().skip(1).step_by(2).collect();
                assert_eq!(rest, kept, "removal of {gone:?} from {list:?}");
            }
        }
    }
}
