//! The runtime-selectable storage backend a [`Database`](crate::Database)
//! holds, and its static dispatch over the [`TripleSource`] /
//! [`MutableStore`] seam (re-exported as `crate::store::Backend`): the
//! in-memory store, the on-disk [`DiskTriples`](crate::kvstore::DiskTriples)
//! of a Stream-mode database, and RocksDB (feature `rocksdb`).

use std::ops::ControlFlow;
use std::sync::Arc;

use crate::model::id::{EntityLiteralId, PredId};
use crate::model::IdTriple;
use crate::signature::Signature;

use super::{
    ByObject, DistinctStat, EarlyReader, GroupCounts, GroupSide, IdVisitor, KeptOrder, LentIds,
    MutableStore, ObjectCounts, PairListVisitor, PairVisitor, SubjectRuns, TripleSource,
    TripleStore, TripleVisitor,
};

/// The runtime-selectable storage backend the [`Database`](crate::Database)
/// holds (DESIGN §"Phase 2", route A). It is a [`StorageBackend`](super::StorageBackend)
/// in its own right: it implements [`TripleSource`] + [`MutableStore`] by
/// **statically** dispatching to the active variant (a branch, not a vtable),
/// so the query engine / optimizer / VS-tree / analytics run over it unchanged
/// while the physical store is chosen at construction time.
///
/// The default is `Memory` — every existing constructor wraps a fresh
/// [`TripleStore`], so behaviour with the `rocksdb` feature *off* is identical.
/// An on-disk (`kvstore.kv`) database opened in **Stream** mode evaluates over
/// [`Backend::Disk`] — the B+ trees read on demand, through the reporting
/// [`DiskTriples`](crate::kvstore::DiskTriples) — while one opened in
/// **Materialize** mode evaluates over a `Memory` working set and writes every
/// committed mutation through to its [`DiskStore`](crate::kvstore::DiskStore)
/// (see [`DiskQueryMode`](crate::db::DiskQueryMode)).
// One `Backend` per database: the on-disk variant's size (its store handles and
// counters inline) costs nothing worth a heap indirection on every read.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Backend {
    /// In-memory triple store (the default; three sorted adjacency maps).
    Memory(TripleStore),
    /// The on-disk `kvstore.kv` store of a Stream-mode database: reads go to
    /// the B+ trees through the page cache (a read error fails the running
    /// statement, contract C2), writes by id with a transaction overlay
    /// (contract C5).
    Disk(crate::kvstore::DiskTriples),
    /// Persistent RocksDB triple store (feature `rocksdb`).
    #[cfg(feature = "rocksdb")]
    Rocks(crate::backend::rocks::RocksStore),
}

/// Run `$body` against the inner store of whichever [`Backend`] variant is
/// active, binding it to `$inner`. Pure static dispatch — no trait object.
macro_rules! backend_dispatch {
    ($self:expr, $inner:ident, $body:expr) => {
        match $self {
            Backend::Memory($inner) => $body,
            Backend::Disk($inner) => $body,
            #[cfg(feature = "rocksdb")]
            Backend::Rocks($inner) => $body,
        }
    };
}

impl Backend {
    /// The in-memory store, if this is the `Memory` variant. Lets components
    /// that are intrinsically in-memory (snapshot MVCC, named-graph clones)
    /// borrow the concrete store without a downcast.
    pub fn as_memory(&self) -> Option<&TripleStore> {
        match self {
            Backend::Memory(s) => Some(s),
            _ => None,
        }
    }

    /// The on-disk store of a Stream-mode database, if this is the `Disk`
    /// variant.
    pub fn as_disk(&self) -> Option<&crate::kvstore::DiskTriples> {
        match self {
            Backend::Disk(d) => Some(d),
            _ => None,
        }
    }

    /// Mutable access to the on-disk store, if this is the `Disk` variant.
    pub fn as_disk_mut(&mut self) -> Option<&mut crate::kvstore::DiskTriples> {
        match self {
            Backend::Disk(d) => Some(d),
            _ => None,
        }
    }

    /// The RocksDB store, if this is the `Rocks` variant.
    #[cfg(feature = "rocksdb")]
    pub fn as_rocks(&self) -> Option<&crate::backend::rocks::RocksStore> {
        match self {
            Backend::Rocks(r) => Some(r),
            _ => None,
        }
    }

    /// Mutable access to the RocksDB store, if this is the `Rocks` variant.
    #[cfg(feature = "rocksdb")]
    pub fn as_rocks_mut(&mut self) -> Option<&mut crate::backend::rocks::RocksStore> {
        match self {
            Backend::Rocks(r) => Some(r),
            _ => None,
        }
    }

    /// Collect (and clear) a write error a persistent variant recorded because
    /// [`MutableStore`]'s `bool` results cannot carry one. Always `None` for the
    /// in-memory store, whose writes cannot fail; for the on-disk store it is
    /// [`DiskTriples::take_error`](crate::kvstore::DiskTriples::take_error).
    pub fn take_write_error(&self) -> Option<String> {
        match self {
            Backend::Memory(_) => None,
            Backend::Disk(d) => d.take_error(),
            #[cfg(feature = "rocksdb")]
            Backend::Rocks(r) => r.take_error(),
        }
    }

    /// All predicate ids present in the store (sorted). Not part of
    /// [`TripleSource`] (the engine never needs it), but the schema extractor
    /// does, so it is dispatched here rather than special-cased on the caller.
    pub fn predicates(&self) -> Vec<PredId> {
        match self {
            Backend::Memory(s) => s.predicates().collect(),
            Backend::Disk(d) => d.predicates(),
            #[cfg(feature = "rocksdb")]
            Backend::Rocks(r) => r.predicates(),
        }
    }
}

impl TripleSource for Backend {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        backend_dispatch!(self, s, TripleSource::exists(s, sub, pred, obj))
    }
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        backend_dispatch!(self, s, TripleSource::po_by_s(s, sub))
    }
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::o_by_sp(s, sub, pred))
    }
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        backend_dispatch!(self, s, TripleSource::p_by_so(s, sub, obj))
    }
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        backend_dispatch!(self, s, TripleSource::ps_by_o(s, obj))
    }
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::s_by_po(s, pred, obj))
    }
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        backend_dispatch!(self, s, TripleSource::so_by_p(s, pred))
    }
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::subs_by_p(s, pred))
    }
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::objs_by_p(s, pred))
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::subject_keys(s))
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        backend_dispatch!(self, s, TripleSource::object_keys(s))
    }
    fn triple_count(&self) -> u64 {
        backend_dispatch!(self, s, TripleSource::triple_count(s))
    }
    fn distinct_subjects(&self) -> usize {
        backend_dispatch!(self, s, TripleSource::distinct_subjects(s))
    }
    fn distinct_objects(&self) -> usize {
        backend_dispatch!(self, s, TripleSource::distinct_objects(s))
    }
    fn num_predicates(&self) -> usize {
        backend_dispatch!(self, s, TripleSource::num_predicates(s))
    }
    fn pred_card(&self, pred: PredId) -> usize {
        backend_dispatch!(self, s, TripleSource::pred_card(s, pred))
    }
    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        backend_dispatch!(self, s, TripleSource::pred_distinct_subj(s, pred))
    }
    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        backend_dispatch!(self, s, TripleSource::pred_distinct_obj(s, pred))
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        backend_dispatch!(self, s, TripleSource::iter_all(s))
    }

    // ---- C1 provided methods: dispatched, so a variant's override is used --

    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_po_by_s(s, sub))
    }
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_o_by_sp(s, sub, pred))
    }
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_p_by_so(s, sub, obj))
    }
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_ps_by_o(s, obj))
    }
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_s_by_po(s, pred, obj))
    }
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        backend_dispatch!(self, s, TripleSource::count_so_by_p(s, pred))
    }
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::distinct_p_of_s(s, sub))
    }
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        backend_dispatch!(self, s, TripleSource::distinct_p_of_o(s, obj))
    }
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        backend_dispatch!(self, s, TripleSource::has_subject(s, sub))
    }
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        backend_dispatch!(self, s, TripleSource::has_object(s, obj))
    }
    fn has_predicate(&self, pred: PredId) -> bool {
        backend_dispatch!(self, s, TripleSource::has_predicate(s, pred))
    }
    fn distinct_stat_probes(&self, stat: DistinctStat) -> u64 {
        backend_dispatch!(self, s, TripleSource::distinct_stat_probes(s, stat))
    }

    // ---- whole-predicate reads: dispatched, so a variant's own is used -----

    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        backend_dispatch!(self, s, TripleSource::with_so_by_p(s, pred, f))
    }
    fn with_so_by_p_for_lookups(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        backend_dispatch!(self, s, TripleSource::with_so_by_p_for_lookups(s, pred, f))
    }
    fn ids_by_p(&self, pred: PredId, side: GroupSide) -> LentIds {
        backend_dispatch!(self, s, TripleSource::ids_by_p(s, pred, side))
    }
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        backend_dispatch!(self, s, TripleSource::with_pairs_at_hand(s, pred, f))
    }
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        backend_dispatch!(self, s, TripleSource::pair_list_cost(s, pred))
    }
    fn note_lookups(&self, pred: PredId, cost: u64, cancelled: &dyn Fn() -> bool) {
        backend_dispatch!(
            self,
            s,
            TripleSource::note_lookups(s, pred, cost, cancelled)
        )
    }
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        backend_dispatch!(self, s, TripleSource::listed_entities(s, bits, list))
    }
    fn subject_runs(&self, pred: PredId) -> Option<Box<dyn SubjectRuns + '_>> {
        backend_dispatch!(self, s, TripleSource::subject_runs(s, pred))
    }
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        backend_dispatch!(self, s, TripleSource::by_object(s, pred))
    }
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        backend_dispatch!(self, s, TripleSource::object_counts(s, pred, first_subs))
    }
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        backend_dispatch!(
            self,
            s,
            TripleSource::group_counts(s, pred, side, firsts, make)
        )
    }
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        backend_dispatch!(self, s, TripleSource::value_order(s, pred))
    }

    // ---- bounded reads: dispatched, so a variant's own is used -------------

    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        backend_dispatch!(
            self,
            s,
            TripleSource::count_s_by_po_within(s, pred, obj, limit)
        )
    }
    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        backend_dispatch!(
            self,
            s,
            TripleSource::count_o_by_sp_within(s, sub, pred, limit)
        )
    }
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        backend_dispatch!(
            self,
            s,
            TripleSource::objs_by_p_within(s, pred, max_ids, budget)
        )
    }

    fn scan_per_lookup(&self) -> usize {
        backend_dispatch!(self, s, TripleSource::scan_per_lookup(s))
    }

    fn lookup_cost(&self) -> u64 {
        backend_dispatch!(self, s, TripleSource::lookup_cost(s))
    }

    fn exists_cost(&self) -> Option<u64> {
        backend_dispatch!(self, s, TripleSource::exists_cost(s))
    }

    // ---- lazy scans: dispatched, so a variant's lazy override is used ------

    fn for_each_po_by_s(&self, sub: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_po_by_s(s, sub, f))
    }
    fn for_each_o_by_sp(
        &self,
        sub: EntityLiteralId,
        pred: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_o_by_sp(s, sub, pred, f))
    }
    fn for_each_pair_of(
        &self,
        subs: &[EntityLiteralId],
        pred: PredId,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_pair_of(s, subs, pred, f))
    }
    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_ps_by_o(s, obj, f))
    }
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_s_by_po(s, pred, obj, f))
    }
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_so_by_p(s, pred, f))
    }
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_triple(s, f))
    }
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        backend_dispatch!(
            self,
            s,
            TripleSource::for_each_so_by_p_early(s, pred, reader, f)
        )
    }
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        backend_dispatch!(self, s, TripleSource::for_each_triple_early(s, reader, f))
    }
}

impl MutableStore for Backend {
    fn insert(&mut self, t: IdTriple) -> bool {
        backend_dispatch!(self, s, MutableStore::insert(s, t))
    }
    fn remove(&mut self, t: IdTriple) -> bool {
        backend_dispatch!(self, s, MutableStore::remove(s, t))
    }
    fn bulk_load(&mut self, triples: Vec<IdTriple>) {
        backend_dispatch!(self, s, MutableStore::bulk_load(s, triples))
    }
    // UFCS: `DiskTriples` has inherent `insert_many` / `remove_many` of
    // another signature (counts, by id); through the trait it keeps the
    // one-by-one default, and so does RocksDB. The in-memory store merges a
    // batch into each touched list in one pass.
    fn insert_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        backend_dispatch!(self, s, MutableStore::insert_many(s, triples))
    }
    fn remove_many(&mut self, triples: &[IdTriple]) -> Vec<bool> {
        backend_dispatch!(self, s, MutableStore::remove_many(s, triples))
    }
}

impl Default for Backend {
    fn default() -> Backend {
        Backend::Memory(TripleStore::new())
    }
}
