//! A per-BGP memo of the store's exact counts (C1).
//!
//! Compiling one BGP asks the store for the same counts several times:
//! candidate generation orders a variable's constant edges by their list
//! lengths, and the optimizer's cardinality and distinct-value estimates
//! (`pattern_card`, `build_ndv`) ask for them again. An in-memory store
//! answers each in O(log n); an on-disk one counts a B+ tree key range, one
//! leaf per few hundred entries — at LUBM univ 38 `?x rdf:type
//! ub:GraduateStudent` is a 390-leaf range, asked three times per query.
//! [`CountMemo`] wraps the store for the duration of one `prepare_bgp` and
//! answers a repeated count from its memo. Counts are exact and the store
//! does not change while a statement compiles a BGP, so every answer equals
//! the store's — the plans are unchanged.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::model::id::{EntityLiteralId, PredId};
use crate::model::IdTriple;
use crate::signature::Signature;
use crate::store::{
    ByObject, DistinctStat, EarlyReader, GroupCounts, GroupSide, IdVisitor, KeptOrder, LentIds,
    ObjectCounts, PairListVisitor, PairVisitor, SubjectRuns, TripleSource, TripleVisitor,
};

use super::candidates::ConstEdge;
use super::engine::FxBuildHasher;

/// Which count a memo entry holds.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Count {
    PoByS,
    OBySp,
    PBySo,
    PsByO,
    SByPo,
    SoByP,
    DistinctPOfS,
    DistinctPOfO,
}

/// A [`TripleSource`] that forwards every call to `inner` and memoizes the
/// count methods (see the [module docs](self)).
pub(crate) struct CountMemo<'s, S: TripleSource> {
    inner: &'s S,
    counts: RefCell<HashMap<(Count, u32, u32), u64, FxBuildHasher>>,
}

impl<'s, S: TripleSource> CountMemo<'s, S> {
    pub(crate) fn new(inner: &'s S) -> CountMemo<'s, S> {
        CountMemo {
            inner,
            counts: RefCell::new(HashMap::default()),
        }
    }

    /// Record the exact length of a list read whole (its C1 count).
    pub(crate) fn note(&self, edge: ConstEdge, len: u64) {
        let key = match edge {
            ConstEdge::SubjOf(p, o) => (Count::SByPo, p, o),
            ConstEdge::ObjOf(s, p) => (Count::OBySp, s, p),
            // Distinct values, not the counted pairs.
            ConstEdge::SubjOfAny(_) | ConstEdge::ObjOfAny(_) => return,
        };
        self.counts.borrow_mut().insert(key, len);
    }

    /// The bounded count of `key`: from its memo, else the store's. That one
    /// is not noted: whoever asks for bounded counts (the weighing of an
    /// access path) asks for many, each once.
    fn memo_within(
        &self,
        key: (Count, u32, u32),
        limit: u64,
        count: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        match self.counts.borrow().get(&key) {
            Some(&n) => Some(n.min(limit.saturating_add(1))),
            None => count(),
        }
    }

    fn memo(&self, key: (Count, u32, u32), count: impl FnOnce() -> u64) -> u64 {
        if let Some(&n) = self.counts.borrow().get(&key) {
            return n;
        }
        let n = count();
        self.counts.borrow_mut().insert(key, n);
        n
    }
}

impl<S: TripleSource> TripleSource for CountMemo<'_, S> {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        self.inner.exists(sub, pred, obj)
    }
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.inner.po_by_s(sub)
    }
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        self.inner.o_by_sp(sub, pred)
    }
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        self.inner.p_by_so(sub, obj)
    }
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.inner.ps_by_o(obj)
    }
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        self.inner.s_by_po(pred, obj)
    }
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        self.inner.so_by_p(pred)
    }
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        self.inner.subs_by_p(pred)
    }
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        self.inner.objs_by_p(pred)
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        self.inner.subject_keys()
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        self.inner.object_keys()
    }
    fn triple_count(&self) -> u64 {
        self.inner.triple_count()
    }
    fn distinct_subjects(&self) -> usize {
        self.inner.distinct_subjects()
    }
    fn distinct_objects(&self) -> usize {
        self.inner.distinct_objects()
    }
    fn num_predicates(&self) -> usize {
        self.inner.num_predicates()
    }
    fn pred_card(&self, pred: PredId) -> usize {
        self.inner.pred_card(pred)
    }
    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        self.inner.pred_distinct_subj(pred)
    }
    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        self.inner.pred_distinct_obj(pred)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        self.inner.iter_all()
    }
    fn for_each_po_by_s(&self, sub: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        self.inner.for_each_po_by_s(sub, f)
    }
    fn for_each_o_by_sp(
        &self,
        sub: EntityLiteralId,
        pred: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        self.inner.for_each_o_by_sp(sub, pred, f)
    }
    fn for_each_pair_of(
        &self,
        subs: &[EntityLiteralId],
        pred: PredId,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        self.inner.for_each_pair_of(subs, pred, f)
    }
    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        self.inner.for_each_ps_by_o(obj, f)
    }
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        self.inner.for_each_s_by_po(pred, obj, f)
    }
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        self.inner.for_each_so_by_p(pred, f)
    }
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        self.inner.for_each_triple(f)
    }
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        self.inner.for_each_so_by_p_early(pred, reader, f)
    }
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        self.inner.for_each_triple_early(reader, f)
    }
    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        self.memo((Count::PoByS, sub, 0), || self.inner.count_po_by_s(sub))
    }
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        self.memo((Count::OBySp, sub, pred), || {
            self.inner.count_o_by_sp(sub, pred)
        })
    }
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        self.memo((Count::PBySo, sub, obj), || {
            self.inner.count_p_by_so(sub, obj)
        })
    }
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        self.memo((Count::PsByO, obj, 0), || self.inner.count_ps_by_o(obj))
    }
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        self.memo((Count::SByPo, pred, obj), || {
            self.inner.count_s_by_po(pred, obj)
        })
    }
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        self.memo((Count::SoByP, pred, 0), || self.inner.count_so_by_p(pred))
    }
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        self.memo((Count::DistinctPOfS, sub, 0), || {
            self.inner.distinct_p_of_s(sub)
        })
    }
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        self.memo((Count::DistinctPOfO, obj, 0), || {
            self.inner.distinct_p_of_o(obj)
        })
    }
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        self.inner.has_subject(sub)
    }
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        self.inner.has_object(obj)
    }
    fn has_predicate(&self, pred: PredId) -> bool {
        self.inner.has_predicate(pred)
    }
    fn distinct_stat_probes(&self, stat: DistinctStat) -> u64 {
        self.inner.distinct_stat_probes(stat)
    }
    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        self.inner.with_so_by_p(pred, f)
    }
    fn with_so_by_p_for_lookups(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        self.inner.with_so_by_p_for_lookups(pred, f)
    }
    fn ids_by_p(&self, pred: PredId, side: GroupSide) -> LentIds {
        self.inner.ids_by_p(pred, side)
    }
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        self.inner.with_pairs_at_hand(pred, f)
    }
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        self.inner.pair_list_cost(pred)
    }
    fn note_lookups(&self, pred: PredId, cost: u64, cancelled: &dyn Fn() -> bool) {
        self.inner.note_lookups(pred, cost, cancelled)
    }
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        self.inner.listed_entities(bits, list)
    }
    fn subject_runs(&self, pred: PredId) -> Option<Box<dyn SubjectRuns + '_>> {
        self.inner.subject_runs(pred)
    }
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        self.inner.by_object(pred)
    }
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        self.inner.object_counts(pred, first_subs)
    }
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        self.inner.group_counts(pred, side, firsts, make)
    }
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        self.inner.value_order(pred)
    }
    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        self.memo_within((Count::SByPo, pred, obj), limit, || {
            self.inner.count_s_by_po_within(pred, obj, limit)
        })
    }
    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        self.memo_within((Count::OBySp, sub, pred), limit, || {
            self.inner.count_o_by_sp_within(sub, pred, limit)
        })
    }
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        self.inner.objs_by_p_within(pred, max_ids, budget)
    }
    fn scan_per_lookup(&self) -> usize {
        self.inner.scan_per_lookup()
    }
    fn lookup_cost(&self) -> u64 {
        self.inner.lookup_cost()
    }
    fn exists_cost(&self) -> Option<u64> {
        self.inner.exists_cost()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::value_order::ValueOrders;
    use crate::store::{ObjectRun, Overlay, OverlayView, TripleStore};
    use std::cell::Cell;

    /// Subject 1 with this many triples.
    struct OneRun(u32);

    impl ByObject for OneRun {
        fn step_cost(&self) -> u64 {
            1
        }
        fn seek_cost(&self) -> u64 {
            1
        }
        fn seek(&mut self, from: (u32, u32)) -> Option<(u32, u32)> {
            (from <= (9, self.0)).then_some((9, self.0))
        }
    }

    impl SubjectRuns for OneRun {
        fn seek(&mut self, from: u32) -> Option<(u32, u64)> {
            (from <= 1).then_some((1, u64::from(self.0)))
        }
    }

    /// Counts how often the wrapped store is asked for `count_s_by_po`.
    struct Counting {
        store: TripleStore,
        asked: Cell<u32>,
        /// The predicate and the cost of the last look-ups it was told of.
        heard: Cell<(u32, u64)>,
        orders: ValueOrders,
    }

    impl TripleSource for Counting {
        fn exists(&self, s: u32, p: u32, o: u32) -> bool {
            self.store.exists(s, p, o)
        }
        fn po_by_s(&self, s: u32) -> Vec<(u32, u32)> {
            TripleSource::po_by_s(&self.store, s)
        }
        fn o_by_sp(&self, s: u32, p: u32) -> Vec<u32> {
            TripleSource::o_by_sp(&self.store, s, p)
        }
        fn p_by_so(&self, s: u32, o: u32) -> Vec<u32> {
            TripleSource::p_by_so(&self.store, s, o)
        }
        fn ps_by_o(&self, o: u32) -> Vec<(u32, u32)> {
            TripleSource::ps_by_o(&self.store, o)
        }
        fn s_by_po(&self, p: u32, o: u32) -> Vec<u32> {
            TripleSource::s_by_po(&self.store, p, o)
        }
        fn so_by_p(&self, p: u32) -> Vec<(u32, u32)> {
            TripleSource::so_by_p(&self.store, p)
        }
        fn subs_by_p(&self, p: u32) -> Vec<u32> {
            TripleSource::subs_by_p(&self.store, p)
        }
        fn objs_by_p(&self, p: u32) -> Vec<u32> {
            TripleSource::objs_by_p(&self.store, p)
        }
        fn subject_keys(&self) -> Vec<u32> {
            TripleSource::subject_keys(&self.store)
        }
        fn object_keys(&self) -> Vec<u32> {
            TripleSource::object_keys(&self.store)
        }
        fn triple_count(&self) -> u64 {
            TripleSource::triple_count(&self.store)
        }
        fn distinct_subjects(&self) -> usize {
            TripleSource::distinct_subjects(&self.store)
        }
        fn distinct_objects(&self) -> usize {
            TripleSource::distinct_objects(&self.store)
        }
        fn num_predicates(&self) -> usize {
            TripleSource::num_predicates(&self.store)
        }
        fn pred_card(&self, p: u32) -> usize {
            TripleSource::pred_card(&self.store, p)
        }
        fn pred_distinct_subj(&self, p: u32) -> usize {
            TripleSource::pred_distinct_subj(&self.store, p)
        }
        fn pred_distinct_obj(&self, p: u32) -> usize {
            TripleSource::pred_distinct_obj(&self.store, p)
        }
        fn iter_all(&self) -> Vec<IdTriple> {
            TripleSource::iter_all(&self.store)
        }
        fn count_s_by_po(&self, p: u32, o: u32) -> u64 {
            self.asked.set(self.asked.get() + 1);
            TripleSource::count_s_by_po(&self.store, p, o)
        }
        fn distinct_stat_probes(&self, _: DistinctStat) -> u64 {
            71
        }
        fn for_each_pair_of(
            &self,
            subs: &[u32],
            p: u32,
            f: &mut PairVisitor<'_>,
        ) -> ControlFlow<()> {
            f(subs.len() as u32, p)
        }
        fn with_so_by_p(&self, _: u32, f: &mut PairListVisitor<'_>) {
            f(&[(7, 7)])
        }
        fn with_so_by_p_for_lookups(&self, _: u32, f: &mut PairListVisitor<'_>) {
            f(&[(7, 8)])
        }
        fn ids_by_p(&self, p: u32, side: GroupSide) -> LentIds {
            Arc::new(vec![p, 60 + side as u32]).into()
        }
        fn with_pairs_at_hand(&self, p: u32, f: &mut PairListVisitor<'_>) -> bool {
            if p != 4 {
                f(&[(7, 9)]);
            }
            p != 4
        }
        fn pair_list_cost(&self, p: u32) -> Option<u64> {
            Some(u64::from(p) + 40)
        }
        fn note_lookups(&self, p: u32, cost: u64, cancelled: &dyn Fn() -> bool) {
            self.heard.set((p, if cancelled() { cost } else { 0 }));
        }
        fn listed_entities(&self, _: &Signature, _: &mut dyn FnMut() -> Vec<u32>) -> Arc<Vec<u32>> {
            Arc::new(vec![99])
        }
        fn subject_runs(&self, p: u32) -> Option<Box<dyn SubjectRuns + '_>> {
            Some(Box::new(OneRun(p)))
        }
        fn by_object(&self, p: u32) -> Option<Box<dyn ByObject + '_>> {
            Some(Box::new(OneRun(p)))
        }
        fn object_counts(&self, p: u32, first_subs: bool) -> Option<ObjectCounts> {
            let runs = vec![ObjectRun {
                obj: 9,
                count: p,
                first_sub: 1,
            }];
            Some(ObjectCounts { runs, first_subs })
        }
        fn group_counts(
            &self,
            p: u32,
            side: GroupSide,
            firsts: bool,
            make: &mut dyn FnMut() -> Option<GroupCounts>,
        ) -> Option<Arc<GroupCounts>> {
            // Kept for one side of a predicate only.
            match (p, side, firsts) {
                (3, GroupSide::Object, true) => Some(Arc::default()),
                _ => make().map(Arc::new),
            }
        }
        fn value_order(&self, p: u32) -> Option<KeptOrder<'_>> {
            let objects = move || vec![p, 5];
            Some(KeptOrder::new(&self.orders, 0, p, 55, objects))
        }
        fn count_s_by_po_within(&self, p: u32, o: u32, limit: u64) -> Option<u64> {
            (p != 4).then_some(u64::from(p * o) + limit)
        }
        fn count_o_by_sp_within(&self, s: u32, p: u32, limit: u64) -> Option<u64> {
            (p != 4).then_some(u64::from(s) + limit)
        }
        fn objs_by_p_within(&self, p: u32, max_ids: usize, budget: u64) -> Option<Vec<u32>> {
            (p != 4).then(|| vec![p, max_ids as u32, budget as u32])
        }
        fn scan_per_lookup(&self) -> usize {
            17
        }
        fn lookup_cost(&self) -> u64 {
            19
        }
        fn exists_cost(&self) -> Option<u64> {
            Some(18)
        }
        fn for_each_so_by_p_early(
            &self,
            p: u32,
            reader: &EarlyReader<'_>,
            f: &mut PairVisitor<'_>,
        ) -> ControlFlow<()> {
            f(p, reader.after as u32)
        }
        fn for_each_triple_early(
            &self,
            reader: &EarlyReader<'_>,
            f: &mut TripleVisitor<'_>,
        ) -> ControlFlow<()> {
            f(IdTriple::new(reader.after as u32, 8, 8))
        }
    }

    /// The methods with a correct default a wrapper would only be slow with
    /// if it did not forward them: `Counting` answers them unlike the
    /// defaults, and the memo and an overlay over it pass the answers on.
    #[test]
    fn the_provided_whole_predicate_reads_are_forwarded() {
        let mut store = TripleStore::new();
        store.bulk_load(vec![IdTriple::new(1, 0, 9), IdTriple::new(2, 1, 9)]);
        let src = Counting {
            store,
            asked: Cell::new(0),
            heard: Cell::default(),
            orders: ValueOrders::default(),
        };
        let check = |wrapper: &dyn TripleSource| {
            assert_eq!(wrapper.distinct_stat_probes(DistinctStat::Subjects), 71);
            let mut lent = Vec::new();
            wrapper.with_so_by_p(3, &mut |l| lent.push(l.to_vec()));
            wrapper.with_so_by_p_for_lookups(3, &mut |l| lent.push(l.to_vec()));
            assert!(wrapper.with_pairs_at_hand(3, &mut |l| lent.push(l.to_vec())));
            assert!(!wrapper.with_pairs_at_hand(4, &mut |l| lent.push(l.to_vec())));
            assert_eq!(lent, [[(7, 7)], [(7, 8)], [(7, 9)]]);
            for side in [GroupSide::Subject, GroupSide::Object] {
                let ids = wrapper.ids_by_p(3, side);
                assert_eq!(ids[..], [3, 60 + side as u32]);
                assert!(ids.try_into_vec().is_err(), "lent, not copied");
            }
            assert_eq!(wrapper.pair_list_cost(3), Some(43));
            src.heard.set((0, 0));
            wrapper.note_lookups(3, 70, &|| true);
            assert_eq!(src.heard.get(), (3, 70));
            let list = &mut || vec![1];
            assert_eq!(*wrapper.listed_entities(&Signature::new(), list), [99]);
            assert_eq!(wrapper.subject_runs(3).unwrap().seek(1), Some((1, 3)));
            assert_eq!(wrapper.by_object(3).unwrap().seek((0, 0)), Some((9, 3)));
            for first_subs in [false, true] {
                let counts = wrapper.object_counts(3, first_subs);
                assert_eq!(counts, src.object_counts(3, first_subs));
                assert!(counts.is_some());
            }
            for (p, side, firsts, kept) in [
                (3, GroupSide::Object, true, true),
                (3, GroupSide::Object, false, false),
                (3, GroupSide::Subject, true, false),
                (4, GroupSide::Object, true, false),
            ] {
                let counts = wrapper.group_counts(p, side, firsts, &mut || None);
                assert_eq!(counts.is_some(), kept, "{p}, {side:?}, {firsts}");
            }
            let kept = wrapper.value_order(3).unwrap();
            assert_eq!((kept.lookup(), kept.objects()), (55, vec![3, 5]));
            assert_eq!(wrapper.count_s_by_po_within(3, 8, 70), Some(94));
            assert_eq!(wrapper.count_s_by_po_within(4, 8, 70), None);
            assert_eq!(wrapper.count_o_by_sp_within(6, 3, 70), Some(76));
            assert_eq!(wrapper.count_o_by_sp_within(6, 4, 70), None);
            assert_eq!(wrapper.objs_by_p_within(3, 8, 70), Some(vec![3, 8, 70]));
            assert_eq!(wrapper.objs_by_p_within(4, 8, 70), None);
            assert_eq!(wrapper.scan_per_lookup(), 17);
            assert_eq!(wrapper.exists_cost(), Some(18));
            assert_eq!(wrapper.lookup_cost(), 19);
            let reader = EarlyReader {
                after: 70,
                cancelled: &|| false,
            };
            let mut seen = Vec::new();
            let flow = wrapper.for_each_so_by_p_early(3, &reader, &mut |s, o| {
                seen.push((s, o));
                ControlFlow::Break(())
            });
            assert_eq!((flow.is_break(), seen), (true, vec![(3, 70)]));
            let mut seen = Vec::new();
            let flow = wrapper.for_each_pair_of(&[4, 6, 7], 3, &mut |s, o| {
                seen.push((s, o));
                ControlFlow::Break(())
            });
            assert_eq!((flow.is_break(), seen), (true, vec![(3, 3)]));
        };
        check(&CountMemo::new(&src));
        let mut overlay = Overlay::new();
        check(&OverlayView::new(&src, &overlay));
        // Changes to another predicate change nothing (but the entities with
        // some edges, listed anew); changes to this one are counted in, so
        // the base's answers no longer do.
        overlay.insert(&src, IdTriple::new(5, 1, 9));
        let view = OverlayView::new(&src, &overlay);
        assert!(view.object_counts(3, false).is_some());
        assert!(view.value_order(3).is_some() && view.value_order(1).is_none());
        assert_eq!(
            *view.listed_entities(&Signature::new(), &mut || vec![1]),
            [1]
        );
        overlay.insert(&src, IdTriple::new(5, 3, 9));
        let view = OverlayView::new(&src, &overlay);
        assert_eq!(view.object_counts(3, false), None);
        assert_eq!(view.ids_by_p(3, GroupSide::Subject)[..], [5]);
        assert_eq!(view.ids_by_p(3, GroupSide::Object)[..], [9]);
        assert!(view.value_order(3).is_none());
        let mut asked = false;
        let counts = view.group_counts(3, GroupSide::Object, true, &mut || {
            asked = true;
            Some(GroupCounts::default())
        });
        assert!(asked && counts.is_some(), "made of the changed triples");
        // (The base's list, which is empty but costs 43, and the change.)
        assert_eq!(view.pair_list_cost(3), Some(44));
        src.heard.set((0, 0));
        view.note_lookups(3, 70, &|| true);
        assert_eq!(src.heard.get(), (0, 0));
        assert!(view.subject_runs(3).is_none());
        assert!(view.by_object(3).is_none());
        let mut lent = Vec::new();
        view.with_so_by_p(3, &mut |l| lent.push(l.to_vec()));
        view.with_so_by_p_for_lookups(3, &mut |l| lent.push(l.to_vec()));
        assert!(!view.with_pairs_at_hand(3, &mut |l| lent.push(l.to_vec())));
        assert_eq!(lent, [[(5, 9)], [(5, 9)]]);
    }

    #[test]
    fn counts_equal_the_store_and_are_asked_once() {
        let mut store = TripleStore::new();
        store.bulk_load(vec![
            IdTriple::new(1, 0, 9),
            IdTriple::new(2, 0, 9),
            IdTriple::new(2, 1, 3),
            IdTriple::new(3, 1, 9),
        ]);
        let src = Counting {
            store,
            asked: Cell::new(0),
            heard: Cell::default(),
            orders: ValueOrders::default(),
        };
        let memo = CountMemo::new(&src);
        for _ in 0..3 {
            assert_eq!(memo.count_s_by_po(0, 9), 2);
            assert_eq!(memo.count_s_by_po(1, 9), 1);
            assert_eq!(memo.count_s_by_po(1, 4), 0);
        }
        assert_eq!(src.asked.get(), 3, "each count asked once");
        // A bounded count comes from the memo when it is there.
        assert_eq!(memo.count_s_by_po_within(0, 9, 5), Some(2));
        assert_eq!(memo.count_s_by_po_within(0, 9, 1), Some(2));
        assert_eq!(memo.count_s_by_po_within(0, 9, 0), Some(1));
        assert_eq!(memo.count_s_by_po_within(3, 9, 5), Some(32), "the store's");
        // A noted list length answers without asking.
        memo.note(ConstEdge::SubjOf(0, 7), 0);
        assert_eq!(memo.count_s_by_po(0, 7), 0);
        assert_eq!(src.asked.get(), 3);
        // The other counts and every list equal the store's.
        let st = &src.store;
        for x in 0..10 {
            assert_eq!(memo.count_po_by_s(x), TripleSource::count_po_by_s(st, x));
            assert_eq!(memo.count_ps_by_o(x), TripleSource::count_ps_by_o(st, x));
            assert_eq!(
                memo.distinct_p_of_s(x),
                TripleSource::distinct_p_of_s(st, x)
            );
            assert_eq!(
                memo.distinct_p_of_o(x),
                TripleSource::distinct_p_of_o(st, x)
            );
            assert_eq!(memo.po_by_s(x), TripleSource::po_by_s(st, x));
            for y in 0..10 {
                assert_eq!(
                    memo.count_o_by_sp(x, y),
                    TripleSource::count_o_by_sp(st, x, y)
                );
                assert_eq!(
                    memo.count_p_by_so(x, y),
                    TripleSource::count_p_by_so(st, x, y)
                );
            }
        }
        assert_eq!(memo.count_so_by_p(1), 2);
    }
}
