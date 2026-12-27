//! An exact transaction overlay over a [`TripleSource`] (Phase 6, R2-DISKLIB).
//!
//! An [`Overlay`] records the triples a transaction added to and removed from
//! a base store without touching the base; an [`OverlayView`] reads the base
//! *through* the overlay (read-your-writes), and [`Overlay::drain`] hands the
//! net changes to whoever applies them at commit.
//!
//! ## Invariants
//!
//! With `B` the base the overlay was built against:
//!
//! * `added ∩ B = ∅` — an added triple is new;
//! * `removed ⊆ B` — a removed triple existed;
//! * `added ∩ removed = ∅`.
//!
//! [`insert`](Overlay::insert) and [`remove`](Overlay::remove) keep them (they
//! probe the base for the triple when the overlay itself does not decide), so
//! their `bool` results are the **exact** "changed" flags a materialized store
//! would return, and every count of the view is plain arithmetic:
//! `|view range| = |base range| − |removed range| + |added range|`. The base
//! must not change while the overlay holds changes (a transaction's base is
//! frozen until it commits).
//!
//! ## The view
//!
//! [`OverlayView`] implements **all** of [`TripleSource`], including the C1
//! count methods, and answers exactly what a [`TripleStore`] holding
//! `(B − removed) ∪ added` answers, **in the same order** (the ordering
//! contract of the trait):
//!
//! * lists are sorted two-way merges of the base list (minus the removed
//!   entries) and the added list;
//! * counts are exact arithmetic over the three stores;
//! * the distinct counts (`distinct_subjects`, `pred_distinct_subj`,
//!   `num_predicates`, `distinct_p_of_*`, …) probe only the keys the overlay
//!   touches; the global and per-predicate ones are memoized until the
//!   overlay next changes (`distinct_stat_probes` says how many probes one
//!   still takes);
//! * `object_counts` answers only for a predicate no change concerns, from
//!   the base;
//! * `iter_all` merges in `(p, s, o)` order;
//! * the lazy scans (`for_each_*`) visit the same merges, reading the base
//!   through its own lazy scan as far as the visitor goes;
//! * a key the overlay does not touch (no added or removed triple under it)
//!   is answered by the base directly — the untouched-key fast path: the
//!   overlay keeps a small Bloom filter of the subjects, objects and
//!   predicates its changes ever concerned, so reading an untouched key costs
//!   one bit test on top of the base read (a false positive only takes the
//!   exact merge path).

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};

use crate::model::id::{EntityLiteralId, PredId};
use crate::model::IdTriple;
use crate::signature::Signature;

use super::{
    read_scope, ByObject, DistinctStat, EarlyReader, GroupCounts, GroupSide, IdVisitor, KeptOrder,
    LentIds, ObjectCounts, PairListVisitor, PairVisitor, SubjectRuns, TripleSource, TripleStore,
    TripleVisitor,
};

/// The net changes of an [`Overlay`] (see [`Overlay::drain`]): each list in
/// `(s, p, o)` order, without duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayChanges {
    /// Triples to delete from the base (each one is in the base).
    pub removed: Vec<IdTriple>,
    /// Triples to insert into the base (none is in the base).
    pub added: Vec<IdTriple>,
}

impl OverlayChanges {
    /// Whether there is nothing to apply.
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty()
    }

    /// Number of triple changes.
    pub fn len(&self) -> usize {
        self.removed.len() + self.added.len()
    }
}

/// log2 of the bits of a [`KeyFilter`] (8 KiB).
const FILTER_BITS_LOG2: u32 = 16;

/// A one-hash Bloom filter over ids: "never seen" is exact, "maybe" may be a
/// false positive (an id that hashes to a set bit, or one whose changes were
/// undone). It is what makes a read of an untouched key cost one bit test:
/// the view answers from the base when the key's bit is clear. Allocated at
/// the first insertion; only cleared with the whole overlay.
#[derive(Clone, Default)]
struct KeyFilter {
    bits: Vec<u64>,
}

impl std::fmt::Debug for KeyFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set: u32 = self.bits.iter().map(|w| w.count_ones()).sum();
        write!(f, "KeyFilter({set} bits set)")
    }
}

impl KeyFilter {
    #[inline]
    fn slot(id: u32) -> usize {
        // Multiplicative (Fibonacci) hashing: consecutive ids spread out.
        (id.wrapping_mul(0x9E37_79B1) >> (32 - FILTER_BITS_LOG2)) as usize
    }

    fn add(&mut self, id: u32) {
        if self.bits.is_empty() {
            self.bits = vec![0; 1 << (FILTER_BITS_LOG2 - 6)];
        }
        let i = Self::slot(id);
        self.bits[i >> 6] |= 1 << (i & 63);
    }

    #[inline]
    fn may_contain(&self, id: u32) -> bool {
        let i = Self::slot(id);
        self.bits
            .get(i >> 6)
            .is_some_and(|w| w & (1 << (i & 63)) != 0)
    }
}

/// The changes of one transaction, kept apart from its base (see the module
/// docs for the invariants).
#[derive(Debug, Default)]
pub struct Overlay {
    added: TripleStore,
    removed: TripleStore,
    /// Subjects / objects / predicates of every triple that ever entered
    /// `added` or `removed` (since the last clear).
    subjects: KeyFilter,
    objects: KeyFilter,
    predicates: KeyFilter,
    /// Memoized differences between a view statistic and the base's (cleared
    /// by every change).
    deltas: Mutex<HashMap<DistinctStat, i64>>,
}

impl Clone for Overlay {
    fn clone(&self) -> Overlay {
        Overlay {
            added: self.added.clone(),
            removed: self.removed.clone(),
            subjects: self.subjects.clone(),
            objects: self.objects.clone(),
            predicates: self.predicates.clone(),
            deltas: Mutex::new(HashMap::new()),
        }
    }
}

impl Overlay {
    /// An empty overlay.
    pub fn new() -> Overlay {
        Overlay::default()
    }

    /// Whether the overlay holds no change.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// Number of triple changes held.
    pub fn len(&self) -> usize {
        (self.added.triple_count() + self.removed.triple_count()) as usize
    }

    /// The added triples (none of them is in the base).
    pub fn added(&self) -> &TripleStore {
        &self.added
    }

    /// The removed triples (each of them is in the base).
    pub fn removed(&self) -> &TripleStore {
        &self.removed
    }

    fn changed(&mut self) {
        self.deltas
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Record that `t`'s keys are touched (before it enters a store).
    fn touch(&mut self, t: IdTriple) {
        self.subjects.add(t.sub);
        self.objects.add(t.obj);
        self.predicates.add(t.pred);
    }

    /// Whether some change may concern subject `s` (no false negative).
    #[inline]
    pub fn may_touch_subject(&self, s: EntityLiteralId) -> bool {
        self.subjects.may_contain(s)
    }

    /// Whether some change may concern object `o` (no false negative).
    #[inline]
    pub fn may_touch_object(&self, o: EntityLiteralId) -> bool {
        self.objects.may_contain(o)
    }

    /// Whether some change may concern predicate `p` (no false negative).
    #[inline]
    pub fn may_touch_predicate(&self, p: PredId) -> bool {
        self.predicates.may_contain(p)
    }

    /// Visit the `(s, o)` pairs of `pred` as seen through the overlay, in
    /// order, where `base` visits the base's: the changes are merged in as
    /// it goes, and it stops when `f` breaks.
    pub(crate) fn visit_so_by_p(
        &self,
        pred: PredId,
        base: impl FnOnce(&mut PairVisitor<'_>) -> ControlFlow<()>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.may_touch_predicate(pred) {
            return base(f);
        }
        merge_visit_pairs(
            base,
            self.removed.so_by_p(pred),
            self.added.so_by_p(pred),
            f,
        )
    }

    /// [`visit_so_by_p`](Self::visit_so_by_p) for every triple, in
    /// `(p, s, o)` order.
    pub(crate) fn visit_all(
        &self,
        base: impl FnOnce(&mut TripleVisitor<'_>) -> ControlFlow<()>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        if self.is_empty() {
            return base(f);
        }
        let removed: Vec<IdTriple> = self.removed.iter_all().collect();
        let added: Vec<IdTriple> = self.added.iter_all().collect();
        merge_visit(base, &removed, &added, |t| (t.pred, t.sub, t.obj), f)
    }

    /// Insert `t` as seen through the overlay over `base`. Returns `true`
    /// exactly when `t` was not in `(base − removed) ∪ added` before.
    pub fn insert<B: TripleSource + ?Sized>(&mut self, base: &B, t: IdTriple) -> bool {
        match self.try_insert(t, |t| {
            Ok::<_, std::convert::Infallible>(base.exists(t.sub, t.pred, t.obj))
        }) {
            Ok(changed) => changed,
            Err(never) => match never {},
        }
    }

    /// Remove `t` as seen through the overlay over `base`. Returns `true`
    /// exactly when `t` was in `(base − removed) ∪ added` before.
    pub fn remove<B: TripleSource + ?Sized>(&mut self, base: &B, t: IdTriple) -> bool {
        match self.try_remove(t, |t| {
            Ok::<_, std::convert::Infallible>(base.exists(t.sub, t.pred, t.obj))
        }) {
            Ok(changed) => changed,
            Err(never) => match never {},
        }
    }

    /// [`insert`](Self::insert) with a fallible base probe: `base_exists(t)`
    /// is called only when the overlay itself cannot decide, and its error is
    /// returned unchanged (the overlay is then unchanged).
    pub fn try_insert<E>(
        &mut self,
        t: IdTriple,
        base_exists: impl FnOnce(IdTriple) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if self.removed.exists(t.sub, t.pred, t.obj) {
            // A base triple removed earlier in the transaction comes back.
            self.removed.remove(t);
            self.changed();
            return Ok(true);
        }
        if self.added.exists(t.sub, t.pred, t.obj) || base_exists(t)? {
            return Ok(false);
        }
        self.touch(t);
        self.added.insert(t);
        self.changed();
        Ok(true)
    }

    /// [`remove`](Self::remove) with a fallible base probe (see
    /// [`try_insert`](Self::try_insert)).
    pub fn try_remove<E>(
        &mut self,
        t: IdTriple,
        base_exists: impl FnOnce(IdTriple) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if self.added.exists(t.sub, t.pred, t.obj) {
            self.added.remove(t);
            self.changed();
            return Ok(true);
        }
        if self.removed.exists(t.sub, t.pred, t.obj) || !base_exists(t)? {
            return Ok(false);
        }
        self.touch(t);
        self.removed.insert(t);
        self.changed();
        Ok(true)
    }

    /// Take the net changes, each list in `(s, p, o)` order, leaving the
    /// overlay empty. Applying `removed` then `added` to the base yields
    /// exactly the view's contents.
    pub fn drain(&mut self) -> OverlayChanges {
        let changes = OverlayChanges {
            removed: spo_order(&self.removed),
            added: spo_order(&self.added),
        };
        self.clear();
        changes
    }

    /// Drop every change.
    pub fn clear(&mut self) {
        self.added = TripleStore::new();
        self.removed = TripleStore::new();
        self.subjects = KeyFilter::default();
        self.objects = KeyFilter::default();
        self.predicates = KeyFilter::default();
        self.changed();
    }

    /// Read `base` through this overlay.
    pub fn view<'a, B: TripleSource + ?Sized>(&'a self, base: &'a B) -> OverlayView<'a, B> {
        OverlayView::new(base, self)
    }

    /// How many changed keys the delta under `key` still has to probe: 0 once
    /// it is memoized.
    fn delta_probes(&self, key: DistinctStat) -> u64 {
        let known = self
            .deltas
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&key);
        if known {
            return 0;
        }
        let touched = |changes: &TripleStore| match key {
            DistinctStat::Subjects => changes.distinct_subjects(),
            DistinctStat::Objects => changes.distinct_objects(),
            DistinctStat::Predicates => changes.num_predicates(),
            DistinctStat::SubjectsOf(p) => changes.pred_distinct_subj(p),
            DistinctStat::ObjectsOf(p) => changes.pred_distinct_obj(p),
        };
        (touched(&self.added) + touched(&self.removed)) as u64
    }

    /// The memoized delta under `key`, computing it with `f` once.
    ///
    /// `f` probes the base, whose reads may fail: it runs in a read scope of
    /// its own, and a delta computed from a failed read (the probe answered
    /// 0) is reported to the enclosing statement and **not** memoized, so a
    /// later statement probes again instead of silently using a wrong value
    /// (C1 exactness, C2 isolation).
    fn delta(&self, key: DistinctStat, f: impl FnOnce() -> i64) -> i64 {
        if let Some(&d) = self
            .deltas
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return d;
        }
        // Computed outside the lock: `f` reads the base, which may take its
        // own locks. A racing reader computes the same value.
        let scope = read_scope::ReadScope::enter();
        let d = f();
        let error = scope.take_error();
        drop(scope);
        if let Some(e) = error {
            read_scope::note_read_error(e);
            return d;
        }
        self.deltas
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, d);
        d
    }
}

/// Every triple of `store` in `(s, p, o)` order.
fn spo_order(store: &TripleStore) -> Vec<IdTriple> {
    let mut out = Vec::with_capacity(store.triple_count() as usize);
    for s in store.subject_keys() {
        out.extend(
            store
                .po_by_s(s)
                .iter()
                .map(|&(p, o)| IdTriple::new(s, p, o)),
        );
    }
    out
}

/// `(base − removed) ∪ added` over ascending, duplicate-free lists, compared
/// by `key`; the result is ascending and duplicate-free. Entries of `removed`
/// that are not in `base` are ignored, and an `added` entry equal to a kept
/// base entry appears once.
fn merge_by<T: Copy, K: Ord>(
    base: Vec<T>,
    removed: &[T],
    added: &[T],
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    if removed.is_empty() && added.is_empty() {
        return base;
    }
    let mut out = Vec::with_capacity((base.len() + added.len()).saturating_sub(removed.len()));
    let (mut r, mut a) = (0usize, 0usize);
    for x in base {
        let kx = key(&x);
        while r < removed.len() && key(&removed[r]) < kx {
            r += 1;
        }
        if r < removed.len() && key(&removed[r]) == kx {
            r += 1;
            continue;
        }
        while a < added.len() {
            match key(&added[a]).cmp(&kx) {
                std::cmp::Ordering::Less => {
                    out.push(added[a]);
                    a += 1;
                }
                std::cmp::Ordering::Equal => a += 1,
                std::cmp::Ordering::Greater => break,
            }
        }
        out.push(x);
    }
    out.extend_from_slice(&added[a..]);
    out
}

/// [`merge_by`] on the values themselves.
fn merge<T: Copy + Ord>(base: Vec<T>, removed: &[T], added: &[T]) -> Vec<T> {
    merge_by(base, removed, added, |x| *x)
}

/// [`merge_by`], lazily: `base` hands the base list to the visitor it is
/// given (a lazy scan of the base store), and `f` gets the merged list —
/// the very entries `merge_by` returns, in its order — until it breaks.
/// Nothing is collected: the base is read only as far as `f` goes.
fn merge_visit<T: Copy, K: Ord>(
    base: impl FnOnce(&mut dyn FnMut(T) -> ControlFlow<()>) -> ControlFlow<()>,
    removed: &[T],
    added: &[T],
    key: impl Fn(&T) -> K,
    f: &mut dyn FnMut(T) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let (mut r, mut a) = (0usize, 0usize);
    base(&mut |x| {
        let kx = key(&x);
        while r < removed.len() && key(&removed[r]) < kx {
            r += 1;
        }
        if r < removed.len() && key(&removed[r]) == kx {
            r += 1;
            return ControlFlow::Continue(());
        }
        while a < added.len() {
            match key(&added[a]).cmp(&kx) {
                std::cmp::Ordering::Less => {
                    a += 1;
                    f(added[a - 1])?;
                }
                std::cmp::Ordering::Equal => a += 1,
                std::cmp::Ordering::Greater => break,
            }
        }
        f(x)
    })?;
    for &y in &added[a..] {
        f(y)?;
    }
    ControlFlow::Continue(())
}

/// [`merge_visit`] of `(a, b)` pairs, ordered by the pair, with a pair
/// visitor at both ends.
fn merge_visit_pairs(
    base: impl FnOnce(&mut PairVisitor<'_>) -> ControlFlow<()>,
    removed: &[(u32, u32)],
    added: &[(u32, u32)],
    f: &mut PairVisitor<'_>,
) -> ControlFlow<()> {
    merge_visit(
        |g| base(&mut |a, b| g((a, b))),
        removed,
        added,
        |&x| x,
        &mut |(a, b)| f(a, b),
    )
}

/// [`merge_visit`] of ids, with an id visitor at both ends.
fn merge_visit_ids(
    base: impl FnOnce(&mut IdVisitor<'_>) -> ControlFlow<()>,
    removed: &[u32],
    added: &[u32],
    f: &mut IdVisitor<'_>,
) -> ControlFlow<()> {
    merge_visit(|g| base(g), removed, added, |&x| x, f)
}

/// The ascending, duplicate-free union of two ascending, duplicate-free lists.
fn union<T: Copy + Ord>(a: &[T], b: &[T]) -> Vec<T> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// The distinct first components of a list sorted by them.
fn firsts(pairs: &[(u32, u32)]) -> Vec<u32> {
    let mut out: Vec<u32> = pairs.iter().map(|&(a, _)| a).collect();
    out.dedup();
    out
}

/// `base − removed + added` for counts (saturating: a base that failed to
/// read reports 0 and its error through the read scope).
#[inline]
fn adjust(base: u64, removed: u64, added: u64) -> u64 {
    base.saturating_sub(removed) + added
}

/// [`adjust`] if it is at most `limit`, else `limit + 1`, from `base(most)`,
/// the base's count bounded by `most` (`None`: the base does not count so).
fn adjust_within(
    base: impl FnOnce(u64) -> Option<u64>,
    removed: u64,
    added: u64,
    limit: u64,
) -> Option<u64> {
    let over = limit.saturating_add(1);
    let most = limit.saturating_add(removed);
    let base = base(most)?;
    Some(if base > most {
        over
    } else {
        adjust(base, removed, added).min(over)
    })
}

/// How a key's presence changes: `+1` if it appears, `-1` if it disappears.
#[inline]
fn presence_delta(base: u64, removed: u64, added: u64) -> i64 {
    i64::from(adjust(base, removed, added) > 0) - i64::from(base > 0)
}

/// Apply a signed delta to a base statistic.
#[inline]
fn apply_delta(base: usize, delta: i64) -> usize {
    (base as i64 + delta).max(0) as usize
}

/// A base read through an [`Overlay`]: the triples of
/// `(base − removed) ∪ added`, in the trait's contract order (see the module
/// docs). Cheap to build (two references).
pub struct OverlayView<'a, B: TripleSource + ?Sized> {
    base: &'a B,
    overlay: &'a Overlay,
}

impl<B: TripleSource + ?Sized> Clone for OverlayView<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<B: TripleSource + ?Sized> Copy for OverlayView<'_, B> {}

impl<'a, B: TripleSource + ?Sized> OverlayView<'a, B> {
    /// Read `base` through `overlay`.
    pub fn new(base: &'a B, overlay: &'a Overlay) -> OverlayView<'a, B> {
        OverlayView { base, overlay }
    }

    /// The base store.
    pub fn base(&self) -> &'a B {
        self.base
    }

    /// The overlay.
    pub fn overlay(&self) -> &'a Overlay {
        self.overlay
    }

    #[inline]
    fn added(&self) -> &'a TripleStore {
        &self.overlay.added
    }

    #[inline]
    fn removed(&self) -> &'a TripleStore {
        &self.overlay.removed
    }

    /// Whether the overlay holds nothing (every read goes to the base).
    #[inline]
    fn plain(&self) -> bool {
        self.overlay.is_empty()
    }

    /// `+1`/`-1`/`0` for subject `s` gaining / losing / keeping its presence.
    fn subject_delta(&self, s: EntityLiteralId) -> i64 {
        presence_delta(
            self.base.count_po_by_s(s),
            self.removed().count_po_by_s(s),
            self.added().count_po_by_s(s),
        )
    }

    fn object_delta(&self, o: EntityLiteralId) -> i64 {
        presence_delta(
            self.base.count_ps_by_o(o),
            self.removed().count_ps_by_o(o),
            self.added().count_ps_by_o(o),
        )
    }

    fn predicate_delta(&self, p: PredId) -> i64 {
        presence_delta(
            self.base.count_so_by_p(p),
            self.removed().count_so_by_p(p),
            self.added().count_so_by_p(p),
        )
    }

    fn sp_delta(&self, s: EntityLiteralId, p: PredId) -> i64 {
        presence_delta(
            self.base.count_o_by_sp(s, p),
            self.removed().count_o_by_sp(s, p),
            self.added().count_o_by_sp(s, p),
        )
    }

    fn po_delta(&self, p: PredId, o: EntityLiteralId) -> i64 {
        presence_delta(
            self.base.count_s_by_po(p, o),
            self.removed().count_s_by_po(p, o),
            self.added().count_s_by_po(p, o),
        )
    }

    /// Whether the overlay holds a triple with predicate `p`.
    #[inline]
    fn touches_predicate(&self, p: PredId) -> bool {
        self.overlay.may_touch_predicate(p)
            && (!self.added().so_by_p(p).is_empty() || !self.removed().so_by_p(p).is_empty())
    }
}

impl<B: TripleSource + ?Sized> TripleSource for OverlayView<'_, B> {
    // Each keyed read first asks the overlay's key filters: a key no change
    // concerns is answered by the base alone (the untouched-key fast path).

    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        if !self.overlay.may_touch_subject(sub) {
            return self.base.exists(sub, pred, obj);
        }
        if self.added().exists(sub, pred, obj) {
            return true;
        }
        if self.removed().exists(sub, pred, obj) {
            return false;
        }
        self.base.exists(sub, pred, obj)
    }

    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        let base = self.base.po_by_s(sub);
        if !self.overlay.may_touch_subject(sub) {
            return base;
        }
        merge(base, self.removed().po_by_s(sub), self.added().po_by_s(sub))
    }

    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        let base = self.base.o_by_sp(sub, pred);
        if !self.overlay.may_touch_subject(sub) {
            return base;
        }
        let (a, r) = (
            self.added().o_by_sp(sub, pred),
            self.removed().o_by_sp(sub, pred),
        );
        merge(base, &r, &a)
    }

    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        let base = self.base.p_by_so(sub, obj);
        if !self.overlay.may_touch_subject(sub) || !self.overlay.may_touch_object(obj) {
            return base;
        }
        let (a, r) = (
            self.added().p_by_so(sub, obj),
            self.removed().p_by_so(sub, obj),
        );
        merge(base, &r, &a)
    }

    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        let base = self.base.ps_by_o(obj);
        if !self.overlay.may_touch_object(obj) {
            return base;
        }
        merge(base, self.removed().ps_by_o(obj), self.added().ps_by_o(obj))
    }

    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        let base = self.base.s_by_po(pred, obj);
        if !self.overlay.may_touch_object(obj) {
            return base;
        }
        let (a, r) = (
            self.added().s_by_po(pred, obj),
            self.removed().s_by_po(pred, obj),
        );
        merge(base, &r, &a)
    }

    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        let base = self.base.so_by_p(pred);
        if !self.overlay.may_touch_predicate(pred) {
            return base;
        }
        merge(
            base,
            self.removed().so_by_p(pred),
            self.added().so_by_p(pred),
        )
    }

    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        let base = self.base.subs_by_p(pred);
        if !self.touches_predicate(pred) {
            return base;
        }
        // A removed `(s, pred, _)` drops `s` only if no `(s, pred, _)` is left.
        let gone: Vec<u32> = firsts(self.removed().so_by_p(pred))
            .into_iter()
            .filter(|&s| self.count_o_by_sp(s, pred) == 0)
            .collect();
        merge(base, &gone, &self.added().subs_by_p(pred))
    }

    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        let base = self.base.objs_by_p(pred);
        if !self.touches_predicate(pred) {
            return base;
        }
        let gone: Vec<u32> = self
            .removed()
            .objs_by_p(pred)
            .into_iter()
            .filter(|&o| self.count_s_by_po(pred, o) == 0)
            .collect();
        merge(base, &gone, &self.added().objs_by_p(pred))
    }

    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        let base = self.base.subject_keys();
        if self.plain() {
            return base;
        }
        let gone: Vec<u32> = self
            .removed()
            .subject_keys()
            .filter(|&s| self.count_po_by_s(s) == 0)
            .collect();
        let added: Vec<u32> = self.added().subject_keys().collect();
        merge(base, &gone, &added)
    }

    fn object_keys(&self) -> Vec<EntityLiteralId> {
        let base = self.base.object_keys();
        if self.plain() {
            return base;
        }
        let gone: Vec<u32> = self
            .removed()
            .object_keys()
            .filter(|&o| self.count_ps_by_o(o) == 0)
            .collect();
        let added: Vec<u32> = self.added().object_keys().collect();
        merge(base, &gone, &added)
    }

    fn triple_count(&self) -> u64 {
        adjust(
            self.base.triple_count(),
            self.removed().triple_count(),
            self.added().triple_count(),
        )
    }

    fn distinct_subjects(&self) -> usize {
        let base = self.base.distinct_subjects();
        if self.plain() {
            return base;
        }
        let delta = self.overlay.delta(DistinctStat::Subjects, || {
            let added: Vec<u32> = self.added().subject_keys().collect();
            let removed: Vec<u32> = self.removed().subject_keys().collect();
            union(&added, &removed)
                .into_iter()
                .map(|s| self.subject_delta(s))
                .sum()
        });
        apply_delta(base, delta)
    }

    fn distinct_objects(&self) -> usize {
        let base = self.base.distinct_objects();
        if self.plain() {
            return base;
        }
        let delta = self.overlay.delta(DistinctStat::Objects, || {
            let added: Vec<u32> = self.added().object_keys().collect();
            let removed: Vec<u32> = self.removed().object_keys().collect();
            union(&added, &removed)
                .into_iter()
                .map(|o| self.object_delta(o))
                .sum()
        });
        apply_delta(base, delta)
    }

    fn num_predicates(&self) -> usize {
        let base = self.base.num_predicates();
        if self.plain() {
            return base;
        }
        let delta = self.overlay.delta(DistinctStat::Predicates, || {
            let added: Vec<u32> = self.added().predicates().collect();
            let removed: Vec<u32> = self.removed().predicates().collect();
            union(&added, &removed)
                .into_iter()
                .map(|p| self.predicate_delta(p))
                .sum()
        });
        apply_delta(base, delta)
    }

    fn pred_card(&self, pred: PredId) -> usize {
        let base = self.base.pred_card(pred);
        if !self.overlay.may_touch_predicate(pred) {
            return base;
        }
        adjust(
            base as u64,
            self.removed().pred_card(pred) as u64,
            self.added().pred_card(pred) as u64,
        ) as usize
    }

    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        let base = self.base.pred_distinct_subj(pred);
        if !self.touches_predicate(pred) {
            return base;
        }
        let delta = self.overlay.delta(DistinctStat::SubjectsOf(pred), || {
            union(
                &firsts(self.added().so_by_p(pred)),
                &firsts(self.removed().so_by_p(pred)),
            )
            .into_iter()
            .map(|s| self.sp_delta(s, pred))
            .sum()
        });
        apply_delta(base, delta)
    }

    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        let base = self.base.pred_distinct_obj(pred);
        if !self.touches_predicate(pred) {
            return base;
        }
        let delta = self.overlay.delta(DistinctStat::ObjectsOf(pred), || {
            union(
                &self.added().objs_by_p(pred),
                &self.removed().objs_by_p(pred),
            )
            .into_iter()
            .map(|o| self.po_delta(pred, o))
            .sum()
        });
        apply_delta(base, delta)
    }

    fn iter_all(&self) -> Vec<IdTriple> {
        let base = self.base.iter_all();
        if self.plain() {
            return base;
        }
        let removed: Vec<IdTriple> = self.removed().iter_all().collect();
        let added: Vec<IdTriple> = self.added().iter_all().collect();
        merge_by(base, &removed, &added, |t| (t.pred, t.sub, t.obj))
    }

    // ---- lazy scans: the list methods' merges, visited as the base is read --

    fn for_each_po_by_s(&self, sub: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if !self.overlay.may_touch_subject(sub) {
            return self.base.for_each_po_by_s(sub, f);
        }
        merge_visit_pairs(
            |g| self.base.for_each_po_by_s(sub, g),
            self.removed().po_by_s(sub),
            self.added().po_by_s(sub),
            f,
        )
    }

    fn for_each_o_by_sp(
        &self,
        sub: EntityLiteralId,
        pred: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.overlay.may_touch_subject(sub) {
            return self.base.for_each_o_by_sp(sub, pred, f);
        }
        merge_visit_ids(
            |g| self.base.for_each_o_by_sp(sub, pred, g),
            &self.removed().o_by_sp(sub, pred),
            &self.added().o_by_sp(sub, pred),
            f,
        )
    }

    fn for_each_pair_of(
        &self,
        subs: &[EntityLiteralId],
        pred: PredId,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        // (The changes are not listed for it: this is asked for some subjects at a
        // time.)
        if !self.overlay.may_touch_predicate(pred) {
            return self.base.for_each_pair_of(subs, pred, f);
        }
        let mut left = subs;
        while !left.is_empty() {
            // Those before a subject that has changes are read from the base.
            let changed = left
                .iter()
                .position(|&sub| self.overlay.may_touch_subject(sub));
            let (same, rest) = left.split_at(changed.unwrap_or(left.len()));
            if !same.is_empty() {
                self.base.for_each_pair_of(same, pred, f)?;
            }
            left = rest;
            if let Some((&sub, after)) = rest.split_first() {
                self.for_each_o_by_sp(sub, pred, &mut |obj| f(sub, obj))?;
                left = after;
            }
        }
        ControlFlow::Continue(())
    }

    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if !self.overlay.may_touch_object(obj) {
            return self.base.for_each_ps_by_o(obj, f);
        }
        merge_visit_pairs(
            |g| self.base.for_each_ps_by_o(obj, g),
            self.removed().ps_by_o(obj),
            self.added().ps_by_o(obj),
            f,
        )
    }

    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.overlay.may_touch_object(obj) {
            return self.base.for_each_s_by_po(pred, obj, f);
        }
        merge_visit_ids(
            |g| self.base.for_each_s_by_po(pred, obj, g),
            &self.removed().s_by_po(pred, obj),
            &self.added().s_by_po(pred, obj),
            f,
        )
    }

    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        self.overlay
            .visit_so_by_p(pred, |g| self.base.for_each_so_by_p(pred, g), f)
    }

    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        self.overlay.visit_all(|g| self.base.for_each_triple(g), f)
    }

    // (The base's early scan, the changes merged into it as it goes.)
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let base = |g: &mut PairVisitor<'_>| self.base.for_each_so_by_p_early(pred, reader, g);
        self.overlay.visit_so_by_p(pred, base, f)
    }

    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        let base = |g: &mut TripleVisitor<'_>| self.base.for_each_triple_early(reader, g);
        self.overlay.visit_all(base, f)
    }

    // ---- C1: exact arithmetic, probes over the touched keys only ---------

    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        let base = self.base.count_po_by_s(sub);
        if !self.overlay.may_touch_subject(sub) {
            return base;
        }
        adjust(
            base,
            self.removed().count_po_by_s(sub),
            self.added().count_po_by_s(sub),
        )
    }

    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        let base = self.base.count_o_by_sp(sub, pred);
        if !self.overlay.may_touch_subject(sub) {
            return base;
        }
        adjust(
            base,
            self.removed().count_o_by_sp(sub, pred),
            self.added().count_o_by_sp(sub, pred),
        )
    }

    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        let base = self.base.count_p_by_so(sub, obj);
        if !self.overlay.may_touch_subject(sub) || !self.overlay.may_touch_object(obj) {
            return base;
        }
        adjust(
            base,
            self.removed().count_p_by_so(sub, obj),
            self.added().count_p_by_so(sub, obj),
        )
    }

    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        let base = self.base.count_ps_by_o(obj);
        if !self.overlay.may_touch_object(obj) {
            return base;
        }
        adjust(
            base,
            self.removed().count_ps_by_o(obj),
            self.added().count_ps_by_o(obj),
        )
    }

    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        let base = self.base.count_s_by_po(pred, obj);
        if !self.overlay.may_touch_object(obj) {
            return base;
        }
        adjust(
            base,
            self.removed().count_s_by_po(pred, obj),
            self.added().count_s_by_po(pred, obj),
        )
    }

    fn count_so_by_p(&self, pred: PredId) -> u64 {
        let base = self.base.count_so_by_p(pred);
        if !self.overlay.may_touch_predicate(pred) {
            return base;
        }
        adjust(
            base,
            self.removed().count_so_by_p(pred),
            self.added().count_so_by_p(pred),
        )
    }

    fn distinct_stat_probes(&self, stat: DistinctStat) -> u64 {
        self.base
            .distinct_stat_probes(stat)
            .saturating_add(self.overlay.delta_probes(stat))
    }

    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        if !self.overlay.may_touch_predicate(pred) {
            return self.base.with_so_by_p(pred, f);
        }
        f(&self.so_by_p(pred))
    }
    fn with_so_by_p_for_lookups(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        if !self.overlay.may_touch_predicate(pred) {
            return self.base.with_so_by_p_for_lookups(pred, f);
        }
        f(&self.so_by_p(pred))
    }

    fn ids_by_p(&self, pred: PredId, side: GroupSide) -> LentIds {
        if !self.overlay.may_touch_predicate(pred) {
            return self.base.ids_by_p(pred, side);
        }
        match side {
            GroupSide::Subject => self.subs_by_p(pred).into(),
            GroupSide::Object => self.objs_by_p(pred).into(),
        }
    }

    /// The base's for a predicate no change concerns; none for another one.
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        !self.overlay.may_touch_predicate(pred) && self.base.with_pairs_at_hand(pred, f)
    }

    /// The base's cost for a predicate no change concerns; for another one
    /// the base's list is copied, whether the base holds it or not, and
    /// merged with the changes.
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        let base = self.base.pair_list_cost(pred)?;
        if !self.overlay.may_touch_predicate(pred) {
            return Some(base);
        }
        Some(
            base.max(self.base.count_so_by_p(pred))
                .saturating_add(self.removed().count_so_by_p(pred))
                .saturating_add(self.added().count_so_by_p(pred)),
        )
    }

    /// The base hears of a predicate no change concerns: the list of another
    /// one would not serve this view again.
    fn note_lookups(&self, pred: PredId, cost: u64, cancelled: &dyn Fn() -> bool) {
        if !self.overlay.may_touch_predicate(pred) {
            self.base.note_lookups(pred, cost, cancelled);
        }
    }

    /// The base's while there are no changes.
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        if self.overlay.is_empty() {
            return self.base.listed_entities(bits, list);
        }
        Arc::new(list())
    }

    /// The base's for a predicate no change concerns; none for another one.
    fn subject_runs(&self, pred: PredId) -> Option<Box<dyn SubjectRuns + '_>> {
        if self.overlay.may_touch_predicate(pred) {
            return None;
        }
        self.base.subject_runs(pred)
    }

    /// The base's for a predicate no change concerns; none for another one.
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        if self.overlay.may_touch_predicate(pred) {
            return None;
        }
        self.base.by_object(pred)
    }

    /// The base's answer for a predicate no change concerns; no answer for
    /// another one.
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        if self.overlay.may_touch_predicate(pred) {
            return None;
        }
        self.base.object_counts(pred, first_subs)
    }

    /// The base's for a predicate no change concerns; what the changes make of
    /// another one is counted each time.
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        if self.overlay.may_touch_predicate(pred) {
            return make().map(Arc::new);
        }
        self.base.group_counts(pred, side, firsts, make)
    }

    /// The base's for a predicate no change concerns; none for another one.
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        if self.overlay.may_touch_predicate(pred) {
            return None;
        }
        self.base.value_order(pred)
    }

    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        if !self.overlay.may_touch_object(obj) {
            return self.base.count_s_by_po_within(pred, obj, limit);
        }
        adjust_within(
            |most| self.base.count_s_by_po_within(pred, obj, most),
            self.removed().count_s_by_po(pred, obj),
            self.added().count_s_by_po(pred, obj),
            limit,
        )
    }

    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        if !self.overlay.may_touch_subject(sub) {
            return self.base.count_o_by_sp_within(sub, pred, limit);
        }
        adjust_within(
            |most| self.base.count_o_by_sp_within(sub, pred, most),
            self.removed().count_o_by_sp(sub, pred),
            self.added().count_o_by_sp(sub, pred),
            limit,
        )
    }

    fn scan_per_lookup(&self) -> usize {
        self.base.scan_per_lookup()
    }

    fn lookup_cost(&self) -> u64 {
        self.base.lookup_cost()
    }

    fn exists_cost(&self) -> Option<u64> {
        self.base.exists_cost()
    }

    /// The base's list with the changes merged in. A removed triple can take
    /// its object off the list: whether a triple with that object is left is
    /// a count of the base that stops after as many as were removed. All of
    /// it is charged to `budget`.
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        if !self.touches_predicate(pred) {
            return self.base.objs_by_p_within(pred, max_ids, budget);
        }
        let changed = self.added().pred_card(pred) + self.removed().pred_card(pred);
        let maybe_gone = self.removed().pred_distinct_obj(pred);
        let work = changed as u64 + maybe_gone as u64 * 64;
        let budget = budget.checked_sub(work)?;
        let base = self
            .base
            .objs_by_p_within(pred, max_ids.saturating_add(maybe_gone), budget)?;
        let mut gone = Vec::new();
        for o in self.removed().objs_by_p(pred) {
            if self.count_s_by_po_within(pred, o, 0)? == 0 {
                gone.push(o);
            }
        }
        let objects = merge(base, &gone, &self.added().objs_by_p(pred));
        (objects.len() <= max_ids).then_some(objects)
    }

    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        let base = self.base.distinct_p_of_s(sub);
        if !self.overlay.may_touch_subject(sub) {
            return base;
        }
        let (a, r) = (self.added().po_by_s(sub), self.removed().po_by_s(sub));
        if a.is_empty() && r.is_empty() {
            return base;
        }
        let delta: i64 = union(&firsts(a), &firsts(r))
            .into_iter()
            .map(|p| self.sp_delta(sub, p))
            .sum();
        (base as i64 + delta).max(0) as u64
    }

    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        let base = self.base.distinct_p_of_o(obj);
        if !self.overlay.may_touch_object(obj) {
            return base;
        }
        let (a, r) = (self.added().ps_by_o(obj), self.removed().ps_by_o(obj));
        if a.is_empty() && r.is_empty() {
            return base;
        }
        let delta: i64 = union(&firsts(a), &firsts(r))
            .into_iter()
            .map(|p| self.po_delta(p, obj))
            .sum();
        (base as i64 + delta).max(0) as u64
    }

    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        if !self.overlay.may_touch_subject(sub) {
            return self.base.has_subject(sub);
        }
        if self.added().has_subject(sub) {
            return true;
        }
        let removed = self.removed().count_po_by_s(sub);
        if removed == 0 {
            return self.base.has_subject(sub);
        }
        // Never "absent" on a read error (C1).
        read_scope::true_on_read_error(|| self.base.count_po_by_s(sub) > removed)
    }

    fn has_object(&self, obj: EntityLiteralId) -> bool {
        if !self.overlay.may_touch_object(obj) {
            return self.base.has_object(obj);
        }
        if self.added().has_object(obj) {
            return true;
        }
        let removed = self.removed().count_ps_by_o(obj);
        if removed == 0 {
            return self.base.has_object(obj);
        }
        read_scope::true_on_read_error(|| self.base.count_ps_by_o(obj) > removed)
    }

    fn has_predicate(&self, pred: PredId) -> bool {
        if !self.overlay.may_touch_predicate(pred) {
            return self.base.has_predicate(pred);
        }
        if self.added().has_predicate(pred) {
            return true;
        }
        let removed = self.removed().count_so_by_p(pred);
        if removed == 0 {
            return self.base.has_predicate(pred);
        }
        read_scope::true_on_read_error(|| self.base.count_so_by_p(pred) > removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MutableStore;

    fn store(ts: &[(u32, u32, u32)]) -> TripleStore {
        let mut s = TripleStore::new();
        MutableStore::bulk_load(
            &mut s,
            ts.iter().map(|&(a, b, c)| IdTriple::new(a, b, c)).collect(),
        );
        s
    }

    #[test]
    fn merge_keeps_order_and_set_semantics() {
        assert_eq!(merge(vec![1, 3, 5, 7], &[3, 7], &[2, 8]), vec![1, 2, 5, 8]);
        // An added entry equal to a kept base entry appears once; a removed
        // entry absent from the base is ignored.
        assert_eq!(merge(vec![1, 3], &[2], &[3, 4]), vec![1, 3, 4]);
        // An added entry equal to a removed base entry is kept.
        assert_eq!(merge(vec![1, 3, 5], &[3], &[3]), vec![1, 3, 5]);
        assert_eq!(merge(Vec::<u32>::new(), &[], &[1, 2]), vec![1, 2]);
        assert_eq!(union(&[1, 3, 5], &[2, 3, 6]), vec![1, 2, 3, 5, 6]);
    }

    #[test]
    fn flags_are_exact_and_drain_applies() {
        let base = store(&[(1, 0, 2), (1, 1, 3), (2, 0, 2)]);
        let mut ov = Overlay::new();
        assert!(!ov.insert(&base, IdTriple::new(1, 0, 2))); // in base
        assert!(ov.insert(&base, IdTriple::new(3, 0, 2)));
        assert!(!ov.insert(&base, IdTriple::new(3, 0, 2))); // already added
        assert!(ov.remove(&base, IdTriple::new(1, 1, 3)));
        assert!(!ov.remove(&base, IdTriple::new(1, 1, 3))); // already removed
        assert!(!ov.remove(&base, IdTriple::new(9, 9, 9))); // never existed
        assert!(ov.insert(&base, IdTriple::new(1, 1, 3))); // re-added
        assert!(ov.remove(&base, IdTriple::new(3, 0, 2))); // added, then removed
        assert!(ov.remove(&base, IdTriple::new(2, 0, 2)));
        assert_eq!(ov.len(), 1);
        let view = ov.view(&base);
        assert_eq!(view.triple_count(), 2);
        assert_eq!(view.subject_keys(), vec![1]);
        assert_eq!(view.distinct_subjects(), 1);
        assert_eq!(view.object_keys(), vec![2, 3]);
        let changes = ov.drain();
        assert!(ov.is_empty());
        assert_eq!(changes.removed, vec![IdTriple::new(2, 0, 2)]);
        assert!(changes.added.is_empty());
    }

    #[test]
    fn key_filters_have_no_false_negatives() {
        let mut f = KeyFilter::default();
        assert!(!f.may_contain(7), "an empty filter holds nothing");
        let ids: Vec<u32> = (0..5000).map(|i| i * 7919 + 3).collect();
        for &id in &ids {
            f.add(id);
        }
        assert!(ids.iter().all(|&id| f.may_contain(id)));
        // Consecutive ids spread over the bits: few false positives.
        let fp = (1_000_000..1_010_000)
            .filter(|&id| f.may_contain(id))
            .count();
        assert!(fp < 1_500, "{fp} false positives in 10000");

        let base = store(&[(1, 0, 2), (3, 1, 4)]);
        let mut ov = Overlay::new();
        assert!(!ov.may_touch_subject(1));
        ov.insert(&base, IdTriple::new(5, 2, 6));
        assert!(ov.may_touch_subject(5) && ov.may_touch_object(6) && ov.may_touch_predicate(2));
        // An untouched key reads the base alone.
        assert_eq!(ov.view(&base).po_by_s(1), vec![(0, 2)]);
        ov.clear();
        assert!(!ov.may_touch_subject(5));
    }

    #[test]
    fn deltas_are_recomputed_after_a_change() {
        let base = store(&[(1, 0, 2)]);
        let mut ov = Overlay::new();
        ov.insert(&base, IdTriple::new(5, 0, 2));
        assert_eq!(ov.view(&base).distinct_subjects(), 2);
        assert_eq!(ov.view(&base).pred_distinct_subj(0), 2);
        ov.remove(&base, IdTriple::new(1, 0, 2));
        assert_eq!(ov.view(&base).distinct_subjects(), 1);
        assert_eq!(ov.view(&base).pred_distinct_subj(0), 1);
        assert_eq!(ov.view(&base).num_predicates(), 1);
        ov.remove(&base, IdTriple::new(5, 0, 2));
        assert_eq!(ov.view(&base).num_predicates(), 0);
        assert!(!ov.view(&base).has_predicate(0));
    }
}
