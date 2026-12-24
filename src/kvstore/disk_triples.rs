//! `DiskTriples`: the on-disk triple store a Stream-mode database evaluates
//! against (contract C5 of docs/PHASE6_PLAN.md; the payload of the future
//! `Backend::Disk`, wired into `Database` by R3).
//!
//! It wraps a writable [`DiskStore`] and adds three things:
//!
//! * **Reported reads.** Every [`TripleSource`] read goes through the
//!   fallible `DiskStore::try_*` methods; a read error is reported with
//!   [`note_read_error`] (contract C2) — the statement running in the
//!   current [`ReadScope`] fails — and the read answers empty. The counts,
//!   `distinct_*` and `has_*` methods use the store's exact prefix counts;
//!   `has_*` answer `true` on an error. The same reporting reader is available
//!   on its own as [`DiskSource`].
//! * **A transaction overlay.** Between [`begin`](DiskTriples::begin) and
//!   [`commit`](DiskTriples::commit) every triple write lands in an exact
//!   [`Overlay`] and **no triple reaches the pager**: reads see the
//!   transaction's writes through an [`OverlayView`] (read-your-writes),
//!   [`rollback`](DiskTriples::rollback) just drops the overlay, and `commit`
//!   applies named-graph operations, then removals, then additions, each as
//!   one atomic pager operation. (Dictionary terms may reach the pager before
//!   commit: an orphan term is harmless.) Outside a transaction a write is
//!   applied at once (auto-commit).
//! * **A writer gate for snapshot readers.** A [`DiskReadView`] reads the
//!   committed state from other threads without borrowing the `DiskTriples`.
//!   A writer that is about to change the pager *drains* the gate: it marks
//!   it draining (a view that starts now gets [`ViewError::Expired`]), raises
//!   the cancel flag of every reader inside [`DiskReadView::with_base`] (an
//!   evaluator built `with_cancel` on it stops at its next checkpoint), waits
//!   until no reader is left, applies its change and bumps the **epoch**. A
//!   view whose epoch moved is expired, so a snapshot reader sees either the
//!   state it began with or — after retrying on a fresh view — the committed
//!   one, never a torn state. The epoch moves exactly when data changed.
//!
//! ## Durability and the broken state
//!
//! Writes reach the page cache; [`commit_point`](DiskTriples::commit_point)
//! commits them durably (one WAL-protected pager flush). Any write or flush
//! error makes the store **broken**: later writes are refused with an error,
//! reads report a read error (the statement fails) and views answer
//! [`ViewError::Io`], until the database is reopened. Dropping a broken store
//! flushes nothing. A transaction is durable once its commit reached a commit
//! point, but a crash in the middle of applying a very large one can leave
//! part of it on disk (docs/PHASE6_PLAN.md D12).
//!
//! The broken state *is* the shared pager's failed state
//! ([`Pager::failure`]): breaking the store fails the pager, so nothing —
//! not the dictionary sharing it either — writes or commits through it any
//! more, and a pager that failed by itself (a commit of the dictionary's
//! terms that failed after its write-ahead log got its name) breaks the
//! store at once. A reopen replays the log and starts afresh.
//!
//! ## Locking
//!
//! Lock order (C8): gate → pager. The gate's mutex is only ever held for a
//! few instructions; a writer holds the *draining* state (not the mutex)
//! while it takes the pager write lock. A thread that is inside
//! [`DiskReadView::with_base`] and tries to write through the `DiskTriples` of
//! the same database gets an error instead of waiting for itself.

use std::cell::RefCell;
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::dict::{DiskTermSource, Space, TermId};
use crate::error::{GStoreError, Result};
use crate::model::id::{EntityLiteralId, PredId};
use crate::model::IdTriple;
use crate::signature::Signature;
use crate::store::group_counts::KeptGroups;
use crate::store::list_account::{ListAccounts, Walk};
use crate::store::read_scope::{note_read_error, ReadScope};
use crate::store::value_order::ValueOrders;
use crate::store::{
    visit_ids, visit_pairs, ByObject, DistinctStat, EarlyReader, GroupCounts, GroupSide, IdVisitor,
    KeptOrder, MutableStore, ObjectCounts, Overlay, OverlayChanges, OverlayView, PairListVisitor,
    PairVisitor, TripleSource, TripleVisitor,
};

use super::list_cache::{pair_list, CachedList, ListCache, ListKey, Listed, LIST_CACHE_MIN_LEN};
use super::pager::{FailureFlag, Pager};
use super::pos_order::PosOrder;
use super::store::{DiskStore, WalkEnd, TRIPLE_PASS};

// ---- reporting reads ---------------------------------------------------------

/// A [`TripleSource`] over a [`DiskStore`] that **reports** read errors (C2):
/// every read uses the store's fallible `try_*` method, and an error is noted
/// with [`note_read_error`] and answered as an empty list / `0` / `false`
/// (`true` for the `has_*` methods: an id is never treated as unused when in
/// doubt). Wrap the store a [`DiskReadView::with_base`] closure receives in
/// one, so a snapshot query fails on a read error instead of answering
/// partially.
#[derive(Clone, Copy)]
pub struct DiskSource<'a> {
    store: &'a DiskStore,
}

impl<'a> DiskSource<'a> {
    /// Read `store`, reporting its read errors.
    pub fn new(store: &'a DiskStore) -> DiskSource<'a> {
        DiskSource { store }
    }

    /// The store read.
    pub fn store(&self) -> &'a DiskStore {
        self.store
    }
}

#[cold]
fn report(e: io::Error) {
    note_read_error(format_args!("kvstore read failed: {e}"));
}

#[inline]
fn or_report<T: Default>(r: io::Result<T>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => {
            report(e);
            T::default()
        }
    }
}

#[inline]
fn or_true(r: io::Result<bool>) -> bool {
    match r {
        Ok(v) => v,
        Err(e) => {
            report(e);
            true
        }
    }
}

impl TripleSource for DiskSource<'_> {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        or_report(self.store.try_exists(sub, pred, obj))
    }
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        or_report(self.store.try_po_by_s(sub))
    }
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        or_report(self.store.try_o_by_sp(sub, pred))
    }
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        or_report(self.store.try_p_by_so(sub, obj))
    }
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        or_report(self.store.try_ps_by_o(obj))
    }
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        or_report(self.store.try_s_by_po(pred, obj))
    }
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        or_report(self.store.try_so_by_p(pred))
    }
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        or_report(self.store.try_subs_by_p(pred))
    }
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        or_report(self.store.try_objs_by_p(pred))
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        or_report(self.store.try_subject_keys())
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        or_report(self.store.try_object_keys())
    }
    fn triple_count(&self) -> u64 {
        self.store.triple_count()
    }
    fn distinct_subjects(&self) -> usize {
        self.store.distinct_subject_count()
    }
    fn distinct_objects(&self) -> usize {
        self.store.distinct_object_count()
    }
    fn num_predicates(&self) -> usize {
        self.store.nonempty_predicate_count()
    }
    fn pred_card(&self, pred: PredId) -> usize {
        self.store.pred_num(pred)
    }
    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        self.store.pred_subject_count(pred)
    }
    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        self.store.pred_object_count(pred)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        or_report(self.store.try_iter_all())
    }

    // C1: the store's exact counts, errors reported.
    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        or_report(self.store.try_count_po_by_s(sub))
    }
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        or_report(self.store.try_count_o_by_sp(sub, pred))
    }
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        or_report(self.store.try_count_p_by_so(sub, obj))
    }
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        or_report(self.store.try_count_ps_by_o(obj))
    }
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        or_report(self.store.try_count_s_by_po(pred, obj))
    }
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        or_report(self.store.try_count_so_by_p(pred))
    }
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        or_report(self.store.try_distinct_p_of_s(sub))
    }
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        or_report(self.store.try_distinct_p_of_o(obj))
    }
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        or_true(self.store.try_has_subject(sub))
    }
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        or_true(self.store.try_has_object(obj))
    }
    fn has_predicate(&self, pred: PredId) -> bool {
        or_true(self.store.try_has_predicate(pred))
    }

    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        self.store.pair_list_cost(pred)
    }
    fn object_counts(&self, pred: PredId, _first_subs: bool) -> Option<ObjectCounts> {
        Some(or_report(self.store.try_object_counts(pred)))
    }
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        Some(Box::new(PosOrder::new(self.store, pred)))
    }

    // The bounded reads: a failed one is reported, and no answer.
    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        let n = self.store.try_count_s_by_po_within(pred, obj, limit);
        or_report(n.map(Some))
    }
    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        let n = self.store.try_count_o_by_sp_within(sub, pred, limit);
        or_report(n.map(Some))
    }
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        if !self.store.lists_objects_within(pred, max_ids, budget) {
            return None;
        }
        or_report(self.store.try_objs_by_p(pred).map(Some))
    }

    // A full scan reads a predicate, or a run of small ones, at a time, as far
    // as the visitor goes (`DiskStore::try_for_each_triple`); the other lazy
    // scans keep the defaults (their lists are read whole and sorted anyway,
    // or short).
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        or_report_flow(self.store.try_for_each_triple(f))
    }
    /// Nothing is remembered from one scan to the next here, so each may walk
    /// for as much as the list costs.
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let list = pair_list(pred, self.count_so_by_p(pred));
        let mut walk = ListAccounts::default().walk(0, &list, reader.after);
        match walk_pairs(self.store, pred, &mut walk, reader, f) {
            WalkEnd::Stopped => ControlFlow::Break(()),
            WalkEnd::Done => ControlFlow::Continue(()),
            WalkEnd::Cut(last) => visit_after(&self.so_by_p(pred), last, f),
        }
    }
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        let mut early = true;
        scan_passes(self.store, f, |p, f| {
            let walks = early && self.store.pred_num(p) > TRIPLE_PASS;
            walks.then(|| {
                early = false;
                self.for_each_so_by_p_early(p, reader, &mut |s, o| f(IdTriple::new(s, p, o)))
            })
        })
    }
}

/// Make the `walk` over the pairs of `pred` in `store`
/// ([`DiskStore::try_walk_so_by_p`]), reporting a read error.
fn walk_pairs(
    store: &DiskStore,
    pred: PredId,
    walk: &mut Walk,
    reader: &EarlyReader<'_>,
    f: &mut PairVisitor<'_>,
) -> WalkEnd {
    let end = store.try_walk_so_by_p(pred, walk, reader.cancelled, f);
    end.unwrap_or_else(|e| {
        report(e);
        WalkEnd::Done
    })
}

/// Visit the ascending `pairs` behind `last`, all of them if there is none.
fn visit_after(
    pairs: &[(u32, u32)],
    last: Option<(u32, u32)>,
    f: &mut PairVisitor<'_>,
) -> ControlFlow<()> {
    let from = last.map_or(0, |last| pairs.partition_point(|&x| x <= last));
    visit_pairs(pairs[from..].iter().copied(), f)
}

/// Every triple of `store` in `(p, s, o)` order, a pass at a time as
/// [`DiskStore::try_for_each_triple`] reads them — one predicate, or a run of
/// small ones. `own` is given the predicate that starts a pass, and visits
/// its triples alone if it has a better way.
fn scan_passes(
    store: &DiskStore,
    f: &mut TripleVisitor<'_>,
    mut own: impl FnMut(PredId, &mut TripleVisitor<'_>) -> Option<ControlFlow<()>>,
) -> ControlFlow<()> {
    let mut from = Some(0);
    while let Some(start) = from {
        let p = match store.try_next_predicate(start) {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                report(e);
                break;
            }
        };
        if let Some(flow) = own(p, f) {
            flow?;
            from = p.checked_add(1);
            continue;
        }
        let (pass, next) = match store.try_triple_pass(p, TRIPLE_PASS) {
            Ok(pass) => pass,
            Err(e) => {
                report(e);
                break;
            }
        };
        for (q, pairs) in pass {
            for (s, o) in pairs {
                f(IdTriple::new(s, q, o))?;
            }
        }
        from = next;
    }
    ControlFlow::Continue(())
}

/// The outcome of a lazy scan; a read error is reported and ends the scan
/// as a shorter list would (the statement fails through its read scope).
#[inline]
fn or_report_flow(r: io::Result<ControlFlow<()>>) -> ControlFlow<()> {
    r.unwrap_or_else(|e| {
        report(e);
        ControlFlow::Continue(())
    })
}

// ---- the writer gate -----------------------------------------------------------

/// The mutable part of the gate (behind [`DiskShared::gate`]).
#[derive(Default)]
struct GateState {
    /// Readers inside [`DiskReadView::with_base`].
    readers: usize,
    /// A writer is draining or applying: no reader may start.
    draining: bool,
    /// Id of the next registered reader.
    next_reader: u64,
    /// Each registered reader's cancel flag.
    cancels: Vec<(u64, Arc<AtomicBool>)>,
}

/// State shared by a [`DiskTriples`] and its [`DiskReadView`]s.
pub(crate) struct DiskShared {
    gate: Mutex<GateState>,
    /// Signalled when the last reader leaves.
    left: Condvar,
    /// Bumped after every applied change of the store's contents.
    epoch: AtomicU64,
    /// Set when the `DiskTriples` was dropped or closed.
    closed: AtomicBool,
    /// The first write or flush error; set once, never cleared. It is the
    /// shared pager's [`FailureFlag`]: breaking the store fails the pager,
    /// and a failed pager is a broken store.
    broken: FailureFlag,
}

thread_local! {
    /// The gates (by address) this thread is reading through, innermost last:
    /// a write through one of them from this thread would wait for itself.
    static READING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// How long a writer waits for snapshot readers before it logs a warning
/// (it keeps waiting: a reader that never checks its cancel flag delays it).
const DRAIN_WARN_AFTER: Duration = Duration::from_secs(10);

impl DiskShared {
    fn new(broken: FailureFlag) -> DiskShared {
        DiskShared {
            gate: Mutex::new(GateState::default()),
            left: Condvar::new(),
            epoch: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            broken,
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn key(&self) -> usize {
        self as *const DiskShared as usize
    }

    /// `Err` when this thread is inside one of this store's own snapshot
    /// reads ([`DiskReadView::with_base`]): a drain would wait for itself.
    fn refuse_reentry(&self) -> Result<()> {
        let me = self.key();
        if READING
            .try_with(|r| r.borrow().contains(&me))
            .unwrap_or(false)
        {
            return Err(GStoreError::Database(
                "a write to the on-disk store from inside one of its own snapshot reads \
                 (DiskReadView::with_base) would wait for itself"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Writer side: mark the gate draining, cancel every reader inside it and
    /// wait until none is left. The returned guard ends the drain when
    /// dropped, bumping the epoch first if its `changed` flag is set.
    fn drain(&self) -> Result<Drain<'_>> {
        self.refuse_reentry()?;
        let mut g = self.lock();
        g.draining = true;
        let started = Instant::now();
        let mut warned = false;
        while g.readers > 0 {
            for (_, cancel) in &g.cancels {
                cancel.store(true, Ordering::SeqCst);
            }
            let (guard, _) = self
                .left
                .wait_timeout(g, Duration::from_millis(250))
                .unwrap_or_else(PoisonError::into_inner);
            g = guard;
            if !warned && g.readers > 0 && started.elapsed() >= DRAIN_WARN_AFTER {
                warned = true;
                crate::gs_warn!(
                    "a write to the on-disk store has waited {:?} for {} snapshot reader(s) \
                     to honour their cancel flag",
                    started.elapsed(),
                    g.readers
                );
            }
        }
        Ok(Drain {
            shared: self,
            changed: false,
        })
    }
}

/// An ongoing drain (see [`DiskShared::drain`]).
struct Drain<'a> {
    shared: &'a DiskShared,
    /// Whether the store's contents changed under this drain (bumps the epoch).
    changed: bool,
}

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        if self.changed {
            self.shared.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.shared.lock().draining = false;
    }
}

/// One reader inside the gate; leaving (drop, also on unwind) deregisters it.
struct ReaderGuard<'a> {
    shared: &'a DiskShared,
    id: u64,
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        let me = self.shared.key();
        let _ = READING.try_with(|r| {
            let mut r = r.borrow_mut();
            if let Some(i) = r.iter().rposition(|&k| k == me) {
                r.remove(i);
            }
        });
        let mut g = self.shared.lock();
        g.readers -= 1;
        g.cancels.retain(|(id, _)| *id != self.id);
        if g.readers == 0 {
            self.shared.left.notify_all();
        }
    }
}

// ---- snapshot views --------------------------------------------------------------

/// Why a [`DiskReadView`] could not serve a read.
#[derive(Debug)]
pub enum ViewError {
    /// The store changed (or a writer is changing it) since the view was
    /// taken: re-run the read on the live database.
    Expired,
    /// The [`DiskTriples`] was dropped or closed.
    Closed,
    /// The store could not be read, or a write error broke it.
    Io(io::Error),
}

impl fmt::Display for ViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ViewError::Expired => f.write_str("the snapshot expired: the database changed"),
            ViewError::Closed => f.write_str("the database was closed"),
            ViewError::Io(e) => write!(f, "the snapshot could not be read: {e}"),
        }
    }
}

impl std::error::Error for ViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ViewError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ViewError> for GStoreError {
    fn from(e: ViewError) -> GStoreError {
        match e {
            ViewError::Io(e) => GStoreError::Io(e),
            other => GStoreError::Database(other.to_string()),
        }
    }
}

/// A snapshot of a [`DiskTriples`]' committed state at one epoch, readable
/// from any thread without borrowing the `DiskTriples` (it holds the shared
/// pager and gate). It never sees an open transaction's writes. Cheap to
/// clone; `Send + Sync`.
#[derive(Clone)]
pub struct DiskReadView {
    pager: Arc<RwLock<Pager>>,
    shared: Arc<DiskShared>,
    begin_epoch: u64,
}

impl fmt::Debug for DiskReadView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskReadView")
            .field("begin_epoch", &self.begin_epoch)
            .field("epoch", &self.shared.epoch.load(Ordering::SeqCst))
            .field("closed", &self.shared.closed.load(Ordering::SeqCst))
            .finish()
    }
}

impl DiskReadView {
    /// The epoch this view reads.
    pub fn begin_epoch(&self) -> u64 {
        self.begin_epoch
    }

    /// Whether a read started now could succeed (not expired, closed or
    /// broken). Advisory: a writer may start right after.
    pub fn is_current(&self) -> bool {
        !self.shared.closed.load(Ordering::SeqCst)
            && self.shared.broken.get().is_none()
            && self.shared.epoch.load(Ordering::SeqCst) == self.begin_epoch
            && !self.shared.lock().draining
    }

    /// Run `f` over the store as of this view's epoch. `f` gets a read-only
    /// [`DiskStore`] built for this call (wrap it in a [`DiskSource`] so read
    /// errors are reported) and the reader's cancel flag: a writer raises it
    /// when it needs the gate, and `f` should stop soon after (an
    /// [`Evaluator`](crate::query::Evaluator) built `with_cancel` on it does).
    ///
    /// Errors: [`ViewError::Expired`] if the gate is draining or the epoch
    /// moved — checked before `f` runs and again after it returned (a reader
    /// that was cancelled gets `Expired`, whatever `f` returned) —
    /// [`ViewError::Closed`] after the `DiskTriples` was dropped, and
    /// [`ViewError::Io`] if the store is broken or the view could not be
    /// built. Nothing is retried here: on `Expired` the caller re-runs its
    /// read on the live database (or on a fresh view).
    pub fn with_base<R>(
        &self,
        f: impl FnOnce(&DiskStore, &Arc<AtomicBool>) -> R,
    ) -> std::result::Result<R, ViewError> {
        let shared = &*self.shared;
        let (guard, cancel) = {
            let mut g = shared.lock();
            if shared.closed.load(Ordering::SeqCst) {
                return Err(ViewError::Closed);
            }
            if let Some(e) = shared.broken.get() {
                return Err(ViewError::Io(broken_io(e)));
            }
            if g.draining || shared.epoch.load(Ordering::SeqCst) != self.begin_epoch {
                return Err(ViewError::Expired);
            }
            g.readers += 1;
            let id = g.next_reader;
            g.next_reader += 1;
            let cancel = Arc::new(AtomicBool::new(false));
            g.cancels.push((id, Arc::clone(&cancel)));
            let _ = READING.try_with(|r| r.borrow_mut().push(shared.key()));
            (ReaderGuard { shared, id }, cancel)
        };
        let store = DiskStore::from_shared_pager(Arc::clone(&self.pager)).map_err(|e| match e {
            GStoreError::Io(e) => ViewError::Io(e),
            other => ViewError::Io(io::Error::other(other.to_string())),
        })?;
        let out = f(&store, &cancel);
        drop(store);
        let expired = {
            let g = shared.lock();
            g.draining
                || cancel.load(Ordering::SeqCst)
                || shared.epoch.load(Ordering::SeqCst) != self.begin_epoch
        };
        drop(guard);
        if expired {
            Err(ViewError::Expired)
        } else {
            Ok(out)
        }
    }
}

fn broken_io(e: &str) -> io::Error {
    io::Error::other(format!(
        "the on-disk store is broken by an earlier write error ({e}); reopen the database"
    ))
}

fn broken_error(e: &str) -> GStoreError {
    GStoreError::StorageFailed(format!(
        "the on-disk store is broken by an earlier write error ({e})"
    ))
}

// ---- DiskTriples -------------------------------------------------------------------

/// A named-graph operation queued in a transaction (applied first at commit,
/// in order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedOp {
    /// Insert (`true`) or delete (`false`).
    pub insert: bool,
    /// The graph IRI's entity id.
    pub graph: EntityLiteralId,
    /// The quad's triple.
    pub triple: IdTriple,
}

/// An open transaction: the default-graph overlay and the queued named-graph
/// operations.
#[derive(Debug, Default)]
pub struct DiskTxn {
    overlay: Overlay,
    named_ops: Vec<NamedOp>,
}

impl DiskTxn {
    /// The default-graph changes so far.
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    /// The named-graph operations queued so far, in order.
    pub fn named_ops(&self) -> &[NamedOp] {
        &self.named_ops
    }

    /// Whether the transaction holds no change at all.
    pub fn is_empty(&self) -> bool {
        self.overlay.is_empty() && self.named_ops.is_empty()
    }
}

/// No write failure is injected.
const NO_INJECTION: u64 = u64::MAX;

/// The cost of finding the triples of a subject or an object, for
/// [`KeptOrder`].
const ORDER_LOOKUP: u64 = 256;

/// The on-disk triple store of a Stream-mode database (see the module docs):
/// a [`TripleSource`] + [`MutableStore`] over a [`DiskStore`], with a
/// transaction overlay, a writer gate for [`DiskReadView`]s and a broken
/// state. `Send + Sync`; reads take `&self`, writes `&mut self`.
pub struct DiskTriples {
    store: DiskStore,
    shared: Arc<DiskShared>,
    txn: Option<DiskTxn>,
    /// Whether applied writes wait for a commit point.
    dirty: AtomicBool,
    /// The first write error not yet taken by [`take_error`](Self::take_error)
    /// (the [`MutableStore`] methods can only answer `false`).
    error: Mutex<Option<String>>,
    /// Debug: the number of pager writes to let through before failing one.
    fail_after: AtomicU64,
    /// Long posting lists of the committed store (see [`ListCache`]).
    lists: Mutex<ListCache>,
    /// The groups by size of the committed store's predicates, as counted for
    /// queries.
    groups: KeptGroups,
    /// The distinct objects of the committed store's predicates in `ORDER BY`
    /// order, as made for queries.
    orders: ValueOrders,
    /// Triple and quad changes applied since the last successful commit
    /// point (see [`unsynced_writes`](Self::unsynced_writes)).
    unsynced: AtomicU64,
}

impl fmt::Debug for DiskTriples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskTriples")
            .field("triples", &self.store.triple_count())
            .field("epoch", &self.epoch())
            .field("in_transaction", &self.txn.is_some())
            .field("dirty", &self.is_dirty())
            .field("broken", &self.broken())
            .finish()
    }
}

impl DiskTriples {
    /// Wrap a writable store. A read-only view
    /// ([`DiskStore::from_shared_pager`]) is refused.
    pub fn new(store: DiskStore) -> Result<DiskTriples> {
        if store.is_read_only() {
            return Err(GStoreError::Database(
                "DiskTriples needs a writable DiskStore, not a read-only view".into(),
            ));
        }
        // Statistics the open rebuilt (a file older than them) are written
        // by the first commit point — `sync`, a checkpoint, the close — so
        // the next open does not rebuild them again.
        let dirty = store.stats_rebuilt();
        let broken = store
            .shared_pager()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .failure_flag();
        Ok(DiskTriples {
            store,
            shared: Arc::new(DiskShared::new(broken)),
            txn: None,
            dirty: AtomicBool::new(dirty),
            error: Mutex::new(None),
            fail_after: AtomicU64::new(NO_INJECTION),
            lists: Mutex::new(ListCache::default()),
            groups: KeptGroups::default(),
            orders: ValueOrders::default(),
            unsynced: AtomicU64::new(0),
        })
    }

    /// Open (or create) `kvstore.kv` at `path` with a `cache_pages`-page cache.
    pub fn open<P: AsRef<Path>>(path: P, cache_pages: usize) -> Result<DiskTriples> {
        DiskTriples::new(DiskStore::open(path, cache_pages)?)
    }

    /// The underlying store: the **committed** state (an open transaction's
    /// writes are not in it). Its own [`TripleSource`] impl swallows read
    /// errors; read through `self` (or a [`DiskSource`]) to report them.
    ///
    /// Refused once the store is broken (C5): a commit that failed part-way
    /// may have left some of its operations in the page cache, so the pages
    /// hold neither the old nor the new committed state until a reopen.
    pub fn disk_store(&self) -> Result<&DiskStore> {
        self.check_open()?;
        Ok(&self.store)
    }

    /// The pager shared with the dictionary and the views; refused once the
    /// store is broken, as [`disk_store`](Self::disk_store).
    pub fn shared_pager(&self) -> Result<Arc<RwLock<Pager>>> {
        self.check_open()?;
        Ok(self.store.shared_pager())
    }

    /// The current epoch: bumped after every applied change of the contents.
    pub fn epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::SeqCst)
    }

    /// A snapshot view of the committed state as of now (see
    /// [`DiskReadView`]).
    pub fn read_view(&self) -> DiskReadView {
        DiskReadView {
            pager: self.store.shared_pager(),
            shared: Arc::clone(&self.shared),
            begin_epoch: self.epoch(),
        }
    }

    /// The first write or flush error, if the store is broken (also when
    /// the shared pager failed by itself, see the module docs).
    pub fn broken(&self) -> Option<&str> {
        self.shared.broken.get().map(String::as_str)
    }

    /// How many triple and quad changes were applied to the pages since the
    /// last successful [`commit_point`](Self::commit_point): what a broken
    /// store drops when it is closed without one (unless the failed commit's
    /// write-ahead log was complete, which the next open replays).
    pub fn unsynced_writes(&self) -> u64 {
        self.unsynced.load(Ordering::SeqCst)
    }

    /// Flushes of the store's file that got as far as naming their
    /// write-ahead log ([`Pager::wal_batches`](super::Pager::wal_batches)):
    /// unchanged across a failed commit means nothing of it can survive.
    pub fn wal_batches(&self) -> u64 {
        self.store.wal_batches()
    }

    /// Flushes of the store's file whose write-ahead log's name was made
    /// durable ([`Pager::durable_wal_batches`](super::Pager::durable_wal_batches)):
    /// the next open replays such a batch even when its flush failed later.
    pub fn durable_wal_batches(&self) -> u64 {
        self.store.durable_wal_batches()
    }

    /// Count `n` applied changes towards [`unsynced_writes`](Self::unsynced_writes).
    fn applied(&self, n: u64) {
        self.unsynced.fetch_add(n, Ordering::SeqCst);
    }

    /// A check that fails once this store is broken: for a dictionary
    /// sharing its pager, which must not write through it then
    /// ([`DiskDict::with_write_check`](super::DiskDict::with_write_check)).
    pub fn write_check(&self) -> super::disk_dict::WriteCheck {
        let shared = Arc::clone(&self.shared);
        Arc::new(move || match shared.broken.get() {
            Some(e) => Err(broken_error(e)),
            None => Ok(()),
        })
    }

    /// Whether applied writes wait for a [`commit_point`](Self::commit_point).
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    /// Collect (and clear) the first write error recorded since the last call
    /// (the [`MutableStore`] methods report a failed write as "not applied").
    pub fn take_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Whether a transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// The open transaction, if any.
    pub fn transaction(&self) -> Option<&DiskTxn> {
        self.txn.as_ref()
    }

    /// Whether a `vstree.kv` built beside the store is stale for what this
    /// store reads: stale on disk, or an open transaction adds triples (the
    /// tree, built from committed data, lacks them; read-your-writes would
    /// prune them away). A transaction's removals keep the tree a sound
    /// superset. Use the VS-tree only while this is `false` (C9).
    pub fn vstree_stale(&self) -> bool {
        self.store.vstree_stale()
            || self
                .txn
                .as_ref()
                .is_some_and(|t| !t.overlay.added().is_empty())
    }

    /// Whether the open transaction adds default-graph triples (which a
    /// `vstree.kv` built from committed data lacks; see
    /// [`vstree_stale`](Self::vstree_stale)).
    pub fn transaction_adds(&self) -> bool {
        self.txn
            .as_ref()
            .is_some_and(|t| !t.overlay.added().is_empty())
    }

    /// The predicates with at least one triple in what this store reads
    /// (the committed state and an open transaction's changes), ascending.
    pub fn predicates(&self) -> Vec<PredId> {
        let mut limit = self.store.predicate_stat_limit();
        if let Some(o) = self.overlay() {
            if let Some(p) = o.added().predicates().last() {
                limit = limit.max(p + 1);
            }
        }
        (0..limit).filter(|&p| self.pred_card(p) > 0).collect()
    }

    /// Record that `vstree.kv` was rebuilt from the current contents
    /// (passthrough; persisted at the next commit point).
    pub fn mark_vstree_fresh(&mut self) {
        self.store.mark_vstree_fresh();
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Debug: make the next pager write (a triple or quad write, or a commit
    /// point's flush) fail, which breaks the store.
    #[doc(hidden)]
    pub fn debug_fail_next_write(&self) {
        self.debug_fail_write_after(0);
    }

    /// Debug: let `n` pager writes through, then fail the next one.
    #[doc(hidden)]
    pub fn debug_fail_write_after(&self, n: u64) {
        self.fail_after.store(n, Ordering::SeqCst);
    }

    // ---- errors ------------------------------------------------------------

    fn check_open(&self) -> Result<()> {
        match self.shared.broken.get() {
            Some(e) => Err(broken_error(e)),
            None => Ok(()),
        }
    }

    /// Break the store with `e` (the first error wins) and return `e`.
    fn fail(&self, e: GStoreError) -> GStoreError {
        let msg = e.to_string();
        let _ = self.shared.broken.set(msg.clone());
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(msg);
        e
    }

    /// Note `e` for [`take_error`](Self::take_error) without breaking anything
    /// (a refused write).
    fn note(&self, e: &GStoreError) {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| e.to_string());
    }

    /// Consume one step of an injected failure.
    fn injected(&self) -> Result<()> {
        let n = self.fail_after.load(Ordering::SeqCst);
        match n {
            NO_INJECTION => Ok(()),
            0 => {
                self.fail_after.store(NO_INJECTION, Ordering::SeqCst);
                Err(GStoreError::Database(
                    "injected write failure (debug_fail_next_write)".into(),
                ))
            }
            n => {
                self.fail_after.store(n - 1, Ordering::SeqCst);
                Ok(())
            }
        }
    }

    /// One pager write (an atomic store operation).
    fn apply<R>(&mut self, f: impl FnOnce(&mut DiskStore) -> Result<R>) -> Result<R> {
        self.injected()?;
        f(&mut self.store)
    }

    /// Run `f` (pager writes that report whether data changed) under a drain
    /// of the gate; any error breaks the store.
    fn under_gate(&mut self, f: impl FnOnce(&mut DiskTriples) -> Result<bool>) -> Result<bool> {
        let shared = Arc::clone(&self.shared);
        let mut drain = shared.drain()?;
        match f(self) {
            Ok(changed) => {
                drain.changed = changed;
                if changed {
                    self.dirty.store(true, Ordering::SeqCst);
                }
                Ok(changed)
            }
            Err(e) => {
                // Earlier operations of `f` may have reached the pages.
                drain.changed = true;
                Err(self.fail(e))
            }
        }
    }

    // ---- writes ------------------------------------------------------------

    /// Insert `t` (ids interned in this store's dictionary): into the open
    /// transaction's overlay, or at once (auto-commit). Returns `true` exactly
    /// when `t` was not there before. An error breaks the store.
    pub fn insert_triple(&mut self, t: IdTriple) -> Result<bool> {
        self.check_open()?;
        if let Some(txn) = self.txn.as_mut() {
            let store = &self.store;
            let r = txn
                .overlay
                .try_insert(t, |t| store.try_exists(t.sub, t.pred, t.obj));
            return r.map_err(|e| self.fail(GStoreError::Io(e)));
        }
        match self.store.try_exists(t.sub, t.pred, t.obj) {
            Err(e) => Err(self.fail(GStoreError::Io(e))),
            Ok(true) => Ok(false),
            Ok(false) => {
                let new = self.under_gate(|dt| dt.apply(|st| st.insert_ids(t)))?;
                self.applied(u64::from(new));
                Ok(new)
            }
        }
    }

    /// Remove `t`: from the open transaction's view, or at once (auto-commit).
    /// Returns `true` exactly when `t` was there before. An error breaks the
    /// store.
    pub fn remove_triple(&mut self, t: IdTriple) -> Result<bool> {
        self.check_open()?;
        if let Some(txn) = self.txn.as_mut() {
            let store = &self.store;
            let r = txn
                .overlay
                .try_remove(t, |t| store.try_exists(t.sub, t.pred, t.obj));
            return r.map_err(|e| self.fail(GStoreError::Io(e)));
        }
        match self.store.try_exists(t.sub, t.pred, t.obj) {
            Err(e) => Err(self.fail(GStoreError::Io(e))),
            Ok(false) => Ok(false),
            Ok(true) => {
                let gone = self.under_gate(|dt| dt.apply(|st| st.delete_ids(t)))?;
                self.applied(u64::from(gone));
                Ok(gone)
            }
        }
    }

    /// Insert many triples; returns how many were new. Outside a transaction
    /// the new ones are applied under **one** drain of the gate (one epoch
    /// step).
    pub fn insert_many(&mut self, triples: impl IntoIterator<Item = IdTriple>) -> Result<u64> {
        self.check_open()?;
        if self.txn.is_some() {
            let mut n = 0;
            for t in triples {
                n += u64::from(self.insert_triple(t)?);
            }
            return Ok(n);
        }
        let mut todo: Vec<IdTriple> = triples.into_iter().collect();
        todo.sort_unstable();
        todo.dedup();
        let mut fresh = Vec::with_capacity(todo.len());
        for t in todo {
            match self.store.try_exists(t.sub, t.pred, t.obj) {
                Ok(true) => {}
                Ok(false) => fresh.push(t),
                Err(e) => return Err(self.fail(GStoreError::Io(e))),
            }
        }
        if fresh.is_empty() {
            return Ok(0);
        }
        let mut n = 0u64;
        self.under_gate(|dt| {
            for &t in &fresh {
                n += u64::from(dt.apply(|st| st.insert_ids(t))?);
            }
            Ok(n > 0)
        })?;
        self.applied(n);
        Ok(n)
    }

    /// Remove many triples; returns how many existed. Outside a transaction
    /// the present ones are removed under **one** drain of the gate (one
    /// epoch step) — `CLEAR DEFAULT` of a Stream-mode database.
    pub fn remove_many(&mut self, triples: impl IntoIterator<Item = IdTriple>) -> Result<u64> {
        self.check_open()?;
        if self.txn.is_some() {
            let mut n = 0;
            for t in triples {
                n += u64::from(self.remove_triple(t)?);
            }
            return Ok(n);
        }
        let mut todo: Vec<IdTriple> = triples.into_iter().collect();
        todo.sort_unstable();
        todo.dedup();
        let mut present = Vec::with_capacity(todo.len());
        for t in todo {
            match self.store.try_exists(t.sub, t.pred, t.obj) {
                Ok(true) => present.push(t),
                Ok(false) => {}
                Err(e) => return Err(self.fail(GStoreError::Io(e))),
            }
        }
        if present.is_empty() {
            return Ok(0);
        }
        let mut n = 0u64;
        self.under_gate(|dt| {
            for &t in &present {
                n += u64::from(dt.apply(|st| st.delete_ids(t))?);
            }
            Ok(n > 0)
        })?;
        self.applied(n);
        Ok(n)
    }

    /// Persist a named-graph operation: queued in the open transaction
    /// (applied first at commit, in order), or applied at once. The
    /// in-memory named graphs decide whether something changed; a no-op here
    /// leaves the store (and the epoch) alone.
    pub fn named_op(&mut self, insert: bool, graph: EntityLiteralId, t: IdTriple) -> Result<()> {
        self.check_open()?;
        if let Some(txn) = self.txn.as_mut() {
            txn.named_ops.push(NamedOp {
                insert,
                graph,
                triple: t,
            });
            return Ok(());
        }
        match self.store.try_quad_exists(graph, t) {
            Err(e) => return Err(self.fail(GStoreError::Io(e))),
            Ok(exists) if exists == insert => return Ok(()),
            Ok(_) => {}
        }
        let changed = self.under_gate(|dt| {
            dt.apply(|st| {
                if insert {
                    st.insert_quad_ids(graph, t)
                } else {
                    st.delete_quad_ids(graph, t)
                }
            })
        })?;
        self.applied(u64::from(changed));
        Ok(())
    }

    // ---- id reclamation (R4) ---------------------------------------------------

    /// Whether the store keeps a free-id list (feature `FREE_IDS`): ids are
    /// freed and reused only then.
    pub fn frees_ids(&self) -> bool {
        self.store.frees_ids()
    }

    /// Turn the free-id list on ([`DiskStore::enable_reclaim`]); written at
    /// the next commit point.
    pub fn enable_reclaim(&mut self) -> Result<()> {
        self.check_open()?;
        self.store.enable_reclaim()?;
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Free the ids `ids` (terms nothing references) through the dictionary
    /// `dict` sharing this store's pager — its `*2id` entry and `id2*` slot
    /// go, the id joins the free list or lowers the high-water mark — under
    /// **one** drain of the writer gate, so no snapshot reader is inside the
    /// store while an id changes meaning (the epoch moves). Each id is checked
    /// again first against the committed triple indexes (SPO / OSP prefixes,
    /// the predicate statistics); the named graphs are the caller's to check
    /// (their `GSPO` index is keyed graph-first). A term that is still
    /// referenced — or whose check cannot be read — is refused, and the
    /// store is marked broken rather than corrupted. Returns how many ids
    /// were freed (0 without the `FREE_IDS` feature). Refused inside a
    /// transaction: its frees belong to its commit.
    pub fn free_ids(&mut self, ids: &[TermId], dict: &dyn DiskTermSource) -> Result<usize> {
        self.check_open()?;
        if self.txn.is_some() {
            return Err(GStoreError::Database(
                "free_ids inside a transaction: frees run at its commit".into(),
            ));
        }
        if ids.is_empty() || !self.frees_ids() {
            return Ok(0);
        }
        let mut n = 0usize;
        self.under_gate(|dt| {
            for &t in ids {
                let referenced = match t.space {
                    Space::Predicate => {
                        dt.store.pred_num(t.id) > 0 || dt.store.try_has_predicate(t.id)?
                    }
                    Space::Entity | Space::Literal => {
                        dt.store.try_has_subject(t.id)? || dt.store.try_has_object(t.id)?
                    }
                };
                if referenced {
                    return Err(GStoreError::Database(format!(
                        "refusing to free {} id {}: the store still references it",
                        t.space.name(),
                        t.id
                    )));
                }
                dt.injected()?;
                if dict.free(t.space, t.id)? {
                    n += 1;
                }
            }
            Ok(n > 0)
        })?;
        Ok(n)
    }

    // ---- transactions ----------------------------------------------------------

    /// Open a transaction: from now on triple writes only change its overlay.
    pub fn begin(&mut self) -> Result<()> {
        self.check_open()?;
        if self.txn.is_some() {
            return Err(GStoreError::Database(
                "a transaction is already open on this store".into(),
            ));
        }
        self.txn = Some(DiskTxn::default());
        Ok(())
    }

    /// Commit the open transaction under the gate: its named-graph operations
    /// (in order), then its removals, then its additions, each one atomic
    /// pager operation; then the epoch moves (if anything changed). The
    /// changes are durable at the next [`commit_point`](Self::commit_point).
    ///
    /// A commit from inside one of this store's own snapshot reads
    /// ([`DiskReadView::with_base`] on this thread) is refused before anything
    /// is taken: the transaction stays open, to commit after leaving the
    /// view. Any other failure breaks the store (the transaction is gone
    /// either way).
    pub fn commit(&mut self) -> Result<()> {
        if self.txn.is_none() {
            return Err(GStoreError::Database("no transaction is open".into()));
        }
        self.shared.refuse_reentry()?;
        let txn = self
            .txn
            .take()
            .ok_or_else(|| GStoreError::Database("no transaction is open".into()))?;
        self.check_open()?;
        let DiskTxn {
            mut overlay,
            named_ops,
        } = txn;
        let changes = overlay.drain();
        if changes.is_empty() && named_ops.is_empty() {
            return Ok(());
        }
        if self.under_gate(|dt| dt.apply_changes(&named_ops, &changes))? {
            let n = named_ops.len() + changes.removed.len() + changes.added.len();
            self.applied(n as u64);
        }
        Ok(())
    }

    fn apply_changes(&mut self, named_ops: &[NamedOp], changes: &OverlayChanges) -> Result<bool> {
        let mut changed = false;
        for op in named_ops {
            changed |= self.apply(|st| {
                if op.insert {
                    st.insert_quad_ids(op.graph, op.triple)
                } else {
                    st.delete_quad_ids(op.graph, op.triple)
                }
            })?;
        }
        for &t in &changes.removed {
            changed |= self.apply(|st| st.delete_ids(t))?;
        }
        for &t in &changes.added {
            changed |= self.apply(|st| st.insert_ids(t))?;
        }
        Ok(changed)
    }

    /// Drop the open transaction (the pager is never touched). Returns whether
    /// one was open.
    pub fn rollback(&mut self) -> bool {
        self.txn.take().is_some()
    }

    /// Commit every applied write durably (one WAL-protected pager flush), if
    /// there is any. Refused once broken; a failing flush breaks the store.
    pub fn commit_point(&self) -> Result<()> {
        self.check_open()?;
        if !self.dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        let flushed = self.injected().and_then(|()| self.store.commit());
        match flushed {
            Ok(()) => {
                self.dirty.store(false, Ordering::SeqCst);
                self.unsynced.store(0, Ordering::SeqCst);
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// Close the store: drain the gate (views answer [`ViewError::Closed`]
    /// from now on), drop an open transaction and commit applied writes,
    /// reporting a flush error (dropping does the same, best effort).
    pub fn close(mut self) -> Result<()> {
        self.txn = None;
        self.shut();
        if let Some(e) = self.shared.broken.get() {
            return Err(broken_error(e));
        }
        if self.dirty.load(Ordering::SeqCst) {
            self.store.commit()?;
            self.dirty.store(false, Ordering::SeqCst);
            self.unsynced.store(0, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Drain the gate for good and mark the views closed.
    fn shut(&self) {
        if self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        match self.shared.drain() {
            Ok(drain) => {
                self.shared.closed.store(true, Ordering::SeqCst);
                drop(drain);
            }
            // Dropped from inside one of its own snapshot reads: the views
            // still have to stop.
            Err(_) => self.shared.closed.store(true, Ordering::SeqCst),
        }
    }

    // ---- reads -------------------------------------------------------------

    /// Whether reads may proceed; a broken store reports a read error.
    #[inline]
    fn readable(&self) -> bool {
        match self.shared.broken.get() {
            None => true,
            Some(e) => {
                note_read_error(broken_io(e));
                false
            }
        }
    }

    fn list_cache(&self) -> MutexGuard<'_, ListCache> {
        self.lists.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An id list of the committed store: from the [`ListCache`], or `read`
    /// (whose result is cached when it is long).
    fn cached_ids(&self, key: ListKey, read: impl FnOnce() -> Vec<u32>) -> Vec<u32> {
        self.listed_ids(key, read).into_vec()
    }

    /// [`cached_ids`](Self::cached_ids), lending a cached list instead of
    /// copying it (a lazy scan visits it in place).
    fn listed_ids(&self, key: ListKey, read: impl FnOnce() -> Vec<u32>) -> Listed<u32> {
        let epoch = self.epoch();
        // The cache's guard is released at the end of this statement: the
        // hit is copied out of (or visited in) its `Arc` after that, so
        // concurrent readers of long lists do not queue on the copy.
        let hit = self.list_cache().get(epoch, key);
        if let Some(CachedList::Ids(hit)) = hit {
            return Listed::Cached(hit);
        }
        let list = read();
        if list.len() >= LIST_CACHE_MIN_LEN {
            self.list_cache()
                .put(epoch, key, CachedList::Ids(Arc::from(list.as_slice())));
        }
        Listed::Read(list)
    }

    /// A pair list of the committed store (see [`cached_ids`](Self::cached_ids)).
    fn cached_pairs(
        &self,
        key: ListKey,
        read: impl FnOnce() -> Vec<(u32, u32)>,
    ) -> Vec<(u32, u32)> {
        self.listed_pairs(key, |_| true, read).into_vec()
    }

    /// [`cached_pairs`](Self::cached_pairs), lending a cached list (see
    /// [`listed_ids`](Self::listed_ids)). A long one is cached if `keep` says
    /// so, asked with its length.
    fn listed_pairs(
        &self,
        key: ListKey,
        keep: impl FnOnce(usize) -> bool,
        read: impl FnOnce() -> Vec<(u32, u32)>,
    ) -> Listed<(u32, u32)> {
        let epoch = self.epoch();
        // Copied or visited after the guard is released (see `listed_ids`).
        let hit = self.list_cache().get(epoch, key);
        if let Some(CachedList::Pairs(hit)) = hit {
            return Listed::Cached(hit);
        }
        let list = read();
        if list.len() >= LIST_CACHE_MIN_LEN && keep(list.len()) {
            self.list_cache()
                .put(epoch, key, CachedList::Pairs(Arc::from(list.as_slice())));
        }
        Listed::Read(list)
    }

    /// The list `so_by_p` gives, lent as [`with_so_by_p`] says; a long one
    /// that had to be read is cached if `keep` says so, asked with its length.
    ///
    /// [`with_so_by_p`]: TripleSource::with_so_by_p
    fn lend_pairs(
        &self,
        pred: PredId,
        keep: impl FnOnce(usize) -> bool,
        f: &mut PairListVisitor<'_>,
    ) {
        if !self.readable() {
            return f(&[]);
        }
        let base = DiskSource::new(&self.store);
        match self.overlay_of(pred) {
            Some(overlay) => OverlayView::new(&base, overlay).with_so_by_p(pred, f),
            None => f(self
                .listed_pairs(ListKey::SoByP(pred), keep, || base.so_by_p(pred))
                .as_slice()),
        }
    }

    /// The pairs of `pred` in the committed store for a reader that may stop
    /// early. The list, where the [`ListCache`] holds it. Else a walk from
    /// subject to subject, as far as the predicate's
    /// [account](crate::store::list_account) allows, then the list — read,
    /// and kept if it is long — from where the walk stopped.
    fn for_each_committed_pair(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let epoch = self.epoch();
        let list = pair_list(pred, self.store.pred_num(pred) as u64);
        // (The cache's guard is released before the visitor runs.)
        let (hit, mut walk) = {
            let mut cache = self.list_cache();
            let hit = cache.get(epoch, ListKey::SoByP(pred));
            (hit, cache.accounts().walk(epoch, &list, reader.after))
        };
        if let Some(CachedList::Pairs(hit)) = hit {
            return visit_pairs(hit.iter().copied(), f);
        }
        let last = match walk_pairs(&self.store, pred, &mut walk, reader, f) {
            WalkEnd::Cut(last) => last,
            ended => {
                self.list_cache().accounts().ended(epoch, &list, &walk);
                return match ended {
                    WalkEnd::Stopped => ControlFlow::Break(()),
                    _ => ControlFlow::Continue(()),
                };
            }
        };
        self.list_cache().accounts().cut(epoch, &list, &walk);
        let pairs = self.listed_pairs(
            ListKey::SoByP(pred),
            |_| true,
            || DiskSource::new(&self.store).so_by_p(pred),
        );
        let pairs = pairs.as_slice();
        if let (false, Some(first)) = (list.kept, pairs.first()) {
            let mut cache = self.list_cache();
            cache.accounts().read(epoch, pred, first.0, false);
        }
        visit_after(pairs, last, f)
    }

    /// [`for_each_triple`](TripleSource::for_each_triple) of the committed
    /// store, a pass at a time ([`scan_passes`]), except that a pass's first
    /// predicate is visited from the [`ListCache`] when it holds the
    /// predicate's pairs: a list long enough to be cached starts a pass of
    /// its own (its statistics permitting). What a pass reads is not cached:
    /// a full scan would push the lists queries reuse out of the cache, and
    /// `iter_all`, the list it visits, never used the cache either.
    ///
    /// For an `early` reader the first long predicate is not read at once
    /// ([`for_each_committed_pair`](Self::for_each_committed_pair)), unless
    /// it wants a good part of it. A reader that goes on after it is taken
    /// to read the rest.
    fn for_each_committed_triple(
        &self,
        mut early: Option<&EarlyReader<'_>>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        let epoch = self.epoch();
        scan_passes(&self.store, f, |p, f| {
            // The cache's guard is released at the end of this statement,
            // before the visitor runs: it may read through the cache too.
            let hit = self.list_cache().get(epoch, ListKey::SoByP(p));
            let f = &mut |s, o| f(IdTriple::new(s, p, o));
            if let Some(CachedList::Pairs(hit)) = hit {
                return Some(visit_pairs(hit.iter().copied(), f));
            }
            let pairs = self.store.pred_num(p);
            let reader = early.filter(|r| pairs > TRIPLE_PASS && r.after < pairs / 4)?;
            early = None;
            Some(self.for_each_committed_pair(p, reader, f))
        })
    }

    /// The transaction overlay to read through, if it holds anything.
    #[inline]
    fn overlay(&self) -> Option<&Overlay> {
        self.txn
            .as_ref()
            .map(|t| &t.overlay)
            .filter(|o| !o.is_empty())
    }

    /// The transaction overlay, if it may hold changes of predicate `pred`.
    #[inline]
    fn overlay_of(&self, pred: PredId) -> Option<&Overlay> {
        self.overlay().filter(|o| o.may_touch_predicate(pred))
    }
}

impl Drop for DiskTriples {
    /// Drain the gate, mark the views closed and commit applied writes (best
    /// effort; nothing when broken — the failed pager would refuse anyway,
    /// and the next open replays its write-ahead log). An open transaction
    /// is dropped.
    fn drop(&mut self) {
        if self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        self.shut();
        if self.shared.broken.get().is_none() && self.dirty.load(Ordering::SeqCst) {
            let _ = self.store.commit();
        }
    }
}

/// A long-list read: through the overlay when a transaction holds changes,
/// else from the [`ListCache`] or the store (`$cache` is `cached_ids` or
/// `cached_pairs`); a broken store answers empty after reporting.
macro_rules! read_list {
    ($self:ident, $cache:ident, $key:expr, |$src:ident| $body:expr) => {{
        if !$self.readable() {
            return Vec::new();
        }
        let base = DiskSource::new(&$self.store);
        match $self.overlay() {
            Some(overlay) => {
                let $src = OverlayView::new(&base, overlay);
                $body
            }
            None => $self.$cache($key, || {
                let $src = base;
                $body
            }),
        }
    }};
}

/// Read through the overlay when a transaction holds changes, else straight
/// from the store; a broken store answers `$empty` after reporting.
macro_rules! read {
    ($self:ident, $empty:expr, |$src:ident| $body:expr) => {{
        if !$self.readable() {
            return $empty;
        }
        let base = DiskSource::new(&$self.store);
        match $self.overlay() {
            Some(overlay) => {
                let $src = OverlayView::new(&base, overlay);
                $body
            }
            None => {
                let $src = base;
                $body
            }
        }
    }};
}

/// A lazy scan of a long list (see the lazy scans of `impl TripleSource for
/// DiskTriples`): `$through` over the overlay's view while a transaction
/// holds changes, else `$visit` (`visit_ids` / `visit_pairs`) of the list
/// `$listed` lends; a broken store visits nothing after reporting.
macro_rules! visit_list {
    ($self:ident, $f:ident, |$src:ident| $through:expr, $visit:ident, $listed:expr) => {{
        if !$self.readable() {
            return ControlFlow::Continue(());
        }
        match $self.overlay() {
            Some(overlay) => {
                let base = DiskSource::new(&$self.store);
                let $src = OverlayView::new(&base, overlay);
                $through
            }
            None => {
                let list = $listed;
                $visit(list.as_slice().iter().copied(), $f)
            }
        }
    }};
}

impl TripleSource for DiskTriples {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        read!(self, false, |s| s.exists(sub, pred, obj))
    }
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        read!(self, Vec::new(), |s| s.po_by_s(sub))
    }
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        read!(self, Vec::new(), |s| s.o_by_sp(sub, pred))
    }
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        read!(self, Vec::new(), |s| s.p_by_so(sub, obj))
    }
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        read_list!(self, cached_pairs, ListKey::PsByO(obj), |s| s.ps_by_o(obj))
    }
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        read_list!(self, cached_ids, ListKey::SByPo(pred, obj), |s| s
            .s_by_po(pred, obj))
    }
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        read_list!(self, cached_pairs, ListKey::SoByP(pred), |s| s
            .so_by_p(pred))
    }
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        read_list!(self, cached_ids, ListKey::SubsByP(pred), |s| s
            .subs_by_p(pred))
    }
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        read_list!(self, cached_ids, ListKey::ObjsByP(pred), |s| s
            .objs_by_p(pred))
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        read!(self, Vec::new(), |s| s.subject_keys())
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        read!(self, Vec::new(), |s| s.object_keys())
    }
    fn triple_count(&self) -> u64 {
        read!(self, 0, |s| s.triple_count())
    }
    fn distinct_subjects(&self) -> usize {
        read!(self, 0, |s| s.distinct_subjects())
    }
    fn distinct_objects(&self) -> usize {
        read!(self, 0, |s| s.distinct_objects())
    }
    fn num_predicates(&self) -> usize {
        read!(self, 0, |s| s.num_predicates())
    }
    fn pred_card(&self, pred: PredId) -> usize {
        read!(self, 0, |s| s.pred_card(pred))
    }
    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        read!(self, 0, |s| s.pred_distinct_subj(pred))
    }
    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        read!(self, 0, |s| s.pred_distinct_obj(pred))
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        read!(self, Vec::new(), |s| s.iter_all())
    }

    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.count_po_by_s(sub))
    }
    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        read!(self, 0, |s| s.count_o_by_sp(sub, pred))
    }
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.count_p_by_so(sub, obj))
    }
    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.count_ps_by_o(obj))
    }
    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.count_s_by_po(pred, obj))
    }
    fn count_so_by_p(&self, pred: PredId) -> u64 {
        read!(self, 0, |s| s.count_so_by_p(pred))
    }
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.distinct_p_of_s(sub))
    }
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        read!(self, 0, |s| s.distinct_p_of_o(obj))
    }
    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        read!(self, true, |s| s.has_subject(sub))
    }
    fn has_object(&self, obj: EntityLiteralId) -> bool {
        read!(self, true, |s| s.has_object(obj))
    }
    fn has_predicate(&self, pred: PredId) -> bool {
        read!(self, true, |s| s.has_predicate(pred))
    }
    fn distinct_stat_probes(&self, stat: DistinctStat) -> u64 {
        read!(self, 0, |s| s.distinct_stat_probes(stat))
    }

    /// The list `so_by_p` gives, lent: from the `ListCache` when it is there
    /// (its guard is released before `f` runs), through the overlay while a
    /// transaction holds changes that may concern the predicate (the lists of
    /// the others are the committed store's, which the cache holds). A broken
    /// store lends an empty one after reporting.
    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        self.lend_pairs(pred, |_| true, f)
    }
    /// The same, but the lists in the `ListCache` make room for this one once
    /// only (`ListCache::has_place`).
    fn with_so_by_p_for_lookups(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        let keep = |pairs| self.list_cache().has_place(self.epoch(), pred, pairs);
        self.lend_pairs(pred, keep, f)
    }
    /// A list the `ListCache` holds, if no transaction may have changed it.
    /// Neither its price nor its place is touched by asking for one that is
    /// not there.
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        if !self.readable() || self.overlay_of(pred).is_some() {
            return false;
        }
        let epoch = self.epoch();
        // (The cache's guard is released at the end of this statement.)
        let hit = self.list_cache().get(epoch, ListKey::SoByP(pred));
        let Some(CachedList::Pairs(hit)) = hit else {
            return false;
        };
        f(&hit);
        true
    }
    /// 0 for a list the `ListCache` holds, else what reading it takes, or
    /// less when it was asked for before and will be kept.
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        if !self.readable() {
            return Some(0);
        }
        let base = DiskSource::new(&self.store);
        if let Some(overlay) = self.overlay_of(pred) {
            return OverlayView::new(&base, overlay).pair_list_cost(pred);
        }
        let (epoch, pairs) = (self.epoch(), base.count_so_by_p(pred));
        Some(self.list_cache().price(epoch, pred, pairs))
    }
    /// Kept in the `ListCache` — also a set of few entities, or of none, for
    /// it takes the lists of whole predicates to find that out — unless a
    /// transaction holds changes, or a read failed.
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        if !self.readable() || self.overlay().is_some() {
            return Arc::new(list());
        }
        let (epoch, key) = (self.epoch(), ListKey::Entities(*bits));
        let hit = self.list_cache().get(epoch, key);
        if let Some(CachedList::Set(hit)) = hit {
            return hit;
        }
        let scope = ReadScope::enter();
        let mut set = list();
        let failed = scope.take_error();
        drop(scope);
        set.shrink_to_fit();
        let set = Arc::new(set);
        match failed {
            Some(e) => note_read_error(e),
            None => {
                let kept = CachedList::Set(Arc::clone(&set));
                self.list_cache().put(epoch, key, kept);
            }
        }
        set
    }
    /// Read from the POS leaves each time: the pair list, sorted by subject,
    /// would not be cheaper to count, and it would push other lists out of
    /// the `ListCache`.
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        read!(self, None, |s| s.object_counts(pred, first_subs))
    }
    /// Kept until the store changes; counted each time for a predicate that a
    /// transaction may have changed.
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        if !self.readable() || self.overlay_of(pred).is_some() {
            return make().map(Arc::new);
        }
        let (epoch, triples) = (self.epoch(), self.store.pred_num(pred) as u64);
        self.groups
            .kept_or_made(epoch, triples, (pred, side), firsts, make)
    }
    /// Kept until the store changes; none for a predicate that a transaction
    /// may have changed. Its objects are read past the `ListCache`: they are
    /// read once, and a million of them would push other lists out.
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        if !self.readable() || self.overlay_of(pred).is_some() {
            return None;
        }
        let objects = move || DiskSource::new(&self.store).objs_by_p(pred);
        let epoch = self.epoch();
        let orders = &self.orders;
        Some(KeptOrder::new(orders, epoch, pred, ORDER_LOOKUP, objects))
    }
    /// Read from the POS leaves; none for a predicate that a transaction
    /// may have changed.
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        if !self.readable() || self.overlay_of(pred).is_some() {
            return None;
        }
        Some(Box::new(PosOrder::new(&self.store, pred)))
    }

    fn count_s_by_po_within(&self, pred: PredId, obj: EntityLiteralId, limit: u64) -> Option<u64> {
        read!(self, None, |s| s.count_s_by_po_within(pred, obj, limit))
    }
    fn count_o_by_sp_within(&self, sub: EntityLiteralId, pred: PredId, limit: u64) -> Option<u64> {
        read!(self, None, |s| s.count_o_by_sp_within(sub, pred, limit))
    }
    /// A list the `ListCache` holds costs its copy only; one read for the
    /// caller goes there as [`objs_by_p`](TripleSource::objs_by_p)'s does.
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        if !self.readable() {
            return None;
        }
        if let Some(overlay) = self.overlay() {
            let base = DiskSource::new(&self.store);
            return OverlayView::new(&base, overlay).objs_by_p_within(pred, max_ids, budget);
        }
        let ids = self.store.pred_object_count(pred);
        if ids > max_ids {
            return None;
        }
        let cached = ids as u64 <= budget
            && ids >= LIST_CACHE_MIN_LEN
            && self
                .list_cache()
                .get(self.epoch(), ListKey::ObjsByP(pred))
                .is_some();
        (cached || self.store.objs_by_p_cost(pred) <= budget).then(|| self.objs_by_p(pred))
    }

    // Lazy scans. Through the overlay while a transaction holds changes
    // (its lazy merges over the store); otherwise a long list comes as its
    // list method gives it — from the `ListCache`, or read and cached when
    // long — but a cached one is visited in place instead of copied. The
    // per-key lists (`po_by_s`, `o_by_sp`) keep the defaults.

    fn for_each_ps_by_o(&self, obj: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_list!(self, f, |s| s.for_each_ps_by_o(obj, f), visit_pairs, {
            self.listed_pairs(
                ListKey::PsByO(obj),
                |_| true,
                || DiskSource::new(&self.store).ps_by_o(obj),
            )
        })
    }
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        visit_list!(self, f, |s| s.for_each_s_by_po(pred, obj, f), visit_ids, {
            self.listed_ids(ListKey::SByPo(pred, obj), || {
                DiskSource::new(&self.store).s_by_po(pred, obj)
            })
        })
    }
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        visit_list!(self, f, |s| s.for_each_so_by_p(pred, f), visit_pairs, {
            self.listed_pairs(
                ListKey::SoByP(pred),
                |_| true,
                || DiskSource::new(&self.store).so_by_p(pred),
            )
        })
    }
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        if !self.readable() {
            return ControlFlow::Continue(());
        }
        match self.overlay() {
            Some(overlay) => {
                OverlayView::new(&DiskSource::new(&self.store), overlay).for_each_triple(f)
            }
            None => self.for_each_committed_triple(None, f),
        }
    }
    // The early scans go over the committed store, whose lists the cache
    // holds, with a transaction's changes merged in.
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.readable() {
            return ControlFlow::Continue(());
        }
        let committed = |g: &mut PairVisitor<'_>| self.for_each_committed_pair(pred, reader, g);
        match self.overlay() {
            Some(overlay) => overlay.visit_so_by_p(pred, committed, f),
            None => committed(f),
        }
    }
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.readable() {
            return ControlFlow::Continue(());
        }
        let committed = |g: &mut TripleVisitor<'_>| self.for_each_committed_triple(Some(reader), g);
        match self.overlay() {
            Some(overlay) => overlay.visit_all(committed, f),
            None => committed(f),
        }
    }
}

impl MutableStore for DiskTriples {
    /// [`insert_triple`](DiskTriples::insert_triple); an error answers `false`
    /// and is kept for [`take_error`](DiskTriples::take_error).
    fn insert(&mut self, t: IdTriple) -> bool {
        self.insert_triple(t).unwrap_or_else(|e| {
            self.note(&e);
            false
        })
    }

    /// [`remove_triple`](DiskTriples::remove_triple); an error answers
    /// `false` and is kept for [`take_error`](DiskTriples::take_error).
    fn remove(&mut self, t: IdTriple) -> bool {
        self.remove_triple(t).unwrap_or_else(|e| {
            self.note(&e);
            false
        })
    }

    /// [`insert_many`](DiskTriples::insert_many); an error is kept for
    /// [`take_error`](DiskTriples::take_error).
    fn bulk_load(&mut self, triples: Vec<IdTriple>) {
        if let Err(e) = self.insert_many(triples) {
            self.note(&e);
        }
    }
}

#[allow(dead_code)]
fn assert_send_sync<T: Send + Sync>() {}
#[allow(dead_code)]
fn disk_triples_are_send_and_sync() {
    assert_send_sync::<DiskTriples>();
    assert_send_sync::<DiskReadView>();
}

#[cfg(test)]
mod tests {
    use super::super::list_cache::{LIST_CACHE_BYTES, LIST_ENTRY_OVERHEAD};
    use super::super::store::PAIR_READ_COST;
    use super::*;
    use crate::store::group_counts::Group;
    use crate::store::list_account::PAIR_READ_AGAIN_COST;
    use crate::store::read_scope::ReadScope;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "gstore_disk_triples_{tag}_{}.kv",
            std::process::id()
        ));
        cleanup(&p);
        p
    }

    fn cleanup(p: &Path) {
        let _ = std::fs::remove_file(p);
        let mut wal = p.as_os_str().to_owned();
        wal.push(".wal");
        let _ = std::fs::remove_file(wal);
    }

    /// A store whose ids `0..n` are interned entities and predicates.
    fn seeded(path: &Path, n: u32) -> DiskTriples {
        let mut ds = DiskStore::open(path, 256).unwrap();
        for i in 0..n {
            ds.intern_entity(&format!("<e{i}>")).unwrap();
            ds.intern_predicate(&format!("<p{i}>")).unwrap();
        }
        DiskTriples::new(ds).unwrap()
    }

    #[test]
    fn auto_commit_moves_the_epoch_only_on_change() {
        let p = tmp("epoch");
        let mut dt = seeded(&p, 4);
        let t = IdTriple::new(0, 1, 2);
        assert_eq!(dt.epoch(), 0);
        assert!(dt.insert_triple(t).unwrap());
        assert_eq!(dt.epoch(), 1);
        assert!(!dt.insert_triple(t).unwrap());
        assert_eq!(dt.epoch(), 1);
        assert!(!dt.remove_triple(IdTriple::new(3, 3, 3)).unwrap());
        assert_eq!(dt.epoch(), 1);
        assert!(dt.remove_triple(t).unwrap());
        assert_eq!(dt.epoch(), 2);
        drop(dt);
        cleanup(&p);
    }

    #[test]
    fn a_write_from_inside_a_view_is_refused_not_deadlocked() {
        let p = tmp("reenter");
        let dt = Arc::new(Mutex::new(seeded(&p, 4)));
        let view = dt.lock().unwrap().read_view();
        let r = view.with_base(|_, _| {
            dt.lock()
                .unwrap()
                .insert_triple(IdTriple::new(0, 0, 1))
                .map_err(|e| e.to_string())
        });
        let inner = r.expect("the view itself stays valid");
        assert!(inner.unwrap_err().contains("wait for itself"));
        drop(dt);
        cleanup(&p);
    }

    #[test]
    fn long_lists_are_cached_until_the_store_changes() {
        let p = tmp("lists");
        let mut dt = seeded(&p, 4);
        let n = LIST_CACHE_MIN_LEN as u32 + 10;
        for i in 0..n {
            let e = dt.store.intern_entity(&format!("<m{i}>")).unwrap();
            dt.insert_triple(IdTriple::new(e, 1, 2)).unwrap();
        }
        let first = dt.s_by_po(1, 2);
        assert_eq!(first.len(), n as usize);
        assert_eq!(dt.list_cache().len(), 1, "a long list is cached");
        assert_eq!(dt.s_by_po(1, 2), first, "served from the cache");
        assert_eq!(dt.so_by_p(1).len(), n as usize);
        // A short list is not cached.
        assert!(dt.s_by_po(0, 1).is_empty());
        assert_eq!(dt.list_cache().len(), 2);

        // A write moves the epoch: the cached lists are not used again.
        assert!(dt.insert_triple(IdTriple::new(3, 1, 2)).unwrap());
        let after = dt.s_by_po(1, 2);
        assert_eq!(after.len(), first.len() + 1);
        assert!(after.windows(2).all(|w| w[0] < w[1]), "ascending");
        assert!(after.contains(&3));
        // A transaction's changes read through the overlay, not the cache.
        dt.begin().unwrap();
        assert!(dt.remove_triple(IdTriple::new(3, 1, 2)).unwrap());
        assert_eq!(dt.s_by_po(1, 2), first);
        dt.rollback();
        assert_eq!(dt.s_by_po(1, 2), after);
        drop(dt);
        cleanup(&p);
    }

    /// An early scan of a long predicate gives the pairs of its list in
    /// order, whether it walks to its end, turns to the list anywhere on the
    /// way, or finds the list in the cache; also with a transaction's changes
    /// merged in, before and after the turn. The scan of every triple does so
    /// for its first long predicate.
    #[test]
    fn early_scans_turn_from_the_walk_to_the_list_without_a_seam() {
        let p = tmp("early");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for i in 0..1500u32 {
            a.extend([(3 * i, 1, i % 40), (3 * i, 1, 50 + i % 7)]);
            b.push((3 * i + i % 2, 0, i % 5));
            b.push((3 * i, 2, i));
        }
        let all: Vec<IdTriple> = a
            .iter()
            .chain(&b)
            .map(|&(s, p, o)| IdTriple::new(s, p, o))
            .collect();
        dt.insert_many(all).unwrap();
        let list = pair_list(1, 3000);
        assert_eq!(dt.count_so_by_p(1), 3000);
        let reader = EarlyReader {
            after: 1,
            cancelled: &|| false,
        };
        // The pairs of an early scan that may walk for `budget`, up to `stop`.
        let scan = |dt: &DiskTriples, budget: u64, stop: usize| {
            dt.list_cache().clear(dt.epoch());
            *dt.list_cache().accounts() = ListAccounts::default();
            let spent = Walk {
                spent: list.cost() - budget,
                ..Walk::within(0)
            };
            dt.list_cache().accounts().ended(dt.epoch(), &list, &spent);
            let mut seen = Vec::new();
            let flow = dt.for_each_so_by_p_early(1, &reader, &mut |s, o| {
                seen.push((s, o));
                match seen.len() == stop {
                    true => ControlFlow::Break(()),
                    false => ControlFlow::Continue(()),
                }
            });
            assert_eq!(flow.is_break(), seen.len() == stop);
            (seen, dt.list_cache().len())
        };
        let check = |dt: &DiskTriples, ctx: &str| {
            let want = dt.so_by_p(1);
            let n = want.len();
            let (mut walked, mut turned) = (0, 0);
            for budget in (0..list.cost()).step_by(331).chain([list.cost()]) {
                let (seen, cached) = scan(dt, budget, 0);
                assert_eq!(seen, want, "{ctx}, budget {budget}");
                turned += cached;
                // Again: from the cache, or by a second walk.
                let mut again = Vec::new();
                let _ = dt.for_each_so_by_p_early(1, &reader, &mut |s, o| {
                    again.push((s, o));
                    ControlFlow::Continue(())
                });
                assert_eq!(again, want, "{ctx}, after budget {budget}");
                for stop in [1, 2, n / 3, n - 1, n] {
                    let (seen, cached) = scan(dt, budget, stop);
                    walked += usize::from(cached == 0);
                    assert_eq!(seen, want[..stop], "{ctx}, budget {budget}, stop {stop}");
                }
                let mut all = Vec::new();
                scan(dt, budget, 1);
                let _ = dt.for_each_triple_early(&reader, &mut |t| {
                    all.push(t);
                    ControlFlow::Continue(())
                });
                assert_eq!(all, dt.iter_all(), "{ctx}, budget {budget}");
            }
            assert!(walked > 100 && turned > 100, "{ctx}: {walked}, {turned}");
        };
        check(&dt, "committed");
        dt.begin().unwrap();
        for i in 0..1500u32 {
            match i % 5 {
                0 => dt.remove_triple(IdTriple::new(3 * i, 1, i % 40)).unwrap(),
                1 => dt
                    .insert_triple(IdTriple::new(3 * i + 1, 1, i % 9))
                    .unwrap(),
                2 => dt.insert_triple(IdTriple::new(3 * i, 1, i % 40)).unwrap(),
                3 => dt.insert_triple(IdTriple::new(3 * i, 1, 45)).unwrap(),
                _ => dt.insert_triple(IdTriple::new(3 * i, 3, 1)).unwrap(),
            };
        }
        check(&dt, "in a transaction");
        dt.rollback();
    }

    /// What a series of early scans costs, in page reads' worth of work: no
    /// more than twice what one read of the list does, however far each of
    /// them goes; and one that finds what it wants at once never reads the
    /// list.
    #[test]
    fn early_scans_buy_the_list_when_their_walks_have_cost_it() {
        let p = tmp("series");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        let pairs = (0..4000u32).map(|i| IdTriple::new(i, 1, i % 9));
        dt.insert_many(pairs).unwrap();
        let list = pair_list(1, 4000);
        let reader = EarlyReader {
            after: 1,
            cancelled: &|| false,
        };
        let scan = |stop: usize| {
            let mut n = 0;
            let _ = dt.for_each_so_by_p_early(1, &reader, &mut |_, _| {
                n += 1;
                match n == stop {
                    true => ControlFlow::Break(()),
                    false => ControlFlow::Continue(()),
                }
            });
            let mut cache = dt.list_cache();
            let held = cache.len();
            (
                held,
                list.cost() - cache.accounts().walk(dt.epoch(), &list, 1).budget,
            )
        };
        // One pair each: many scans walk.
        for _ in 0..100 {
            assert_eq!(scan(1).0, 0);
        }
        let (_, spent) = scan(1);
        assert!(spent < list.cost() / 2, "{spent}");
        // A quarter of the subjects each: soon the list is there.
        let mut before = spent;
        let mut scans = 0;
        loop {
            let (held, spent) = scan(1000);
            scans += 1;
            if held == 1 {
                break;
            }
            assert!(spent > before && spent <= list.cost() + 4096, "{spent}");
            before = spent;
        }
        assert!((2..=8).contains(&scans), "{scans}");
        // Most of the list is wanted: it is read without a walk.
        dt.insert_triple(IdTriple::new(9999, 1, 1)).unwrap();
        let reader = EarlyReader {
            after: 3000,
            cancelled: &|| false,
        };
        let _ = dt.for_each_so_by_p_early(1, &reader, &mut |_, _| ControlFlow::Break(()));
        assert_eq!(dt.list_cache().len(), 1);
    }

    /// The first query on a database just opened that needs a few solutions
    /// reads a few pages; a list read whole and sorted for it took hundreds.
    #[test]
    fn a_first_query_that_stops_early_reads_few_pages() {
        struct Dir(std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Dir(tmp("first_query").with_extension("db"));
        let mut nt = String::new();
        for i in 0..30_000 {
            nt += &format!(
                "<http://s/{i}> <http://p> <http://o/{}> .\n",
                i * 7 % 30_000
            );
            nt += &format!("<http://o/{i}> <http://q> \"{}\" .\n", i % 50);
        }
        std::fs::create_dir_all(&dir.0).unwrap();
        let (file, db) = (dir.0.join("data.nt"), dir.0.join("db"));
        std::fs::write(&file, &nt).unwrap();
        crate::Database::build_disk(&db, &[&file]).unwrap();
        let stream = crate::OpenOptions::new().with_disk_query_mode(crate::DiskQueryMode::Stream);
        let reads = |q: &str, rows: usize| {
            let mut db = crate::Database::open_with(&db, &stream).unwrap();
            let before = Pager::file_reads();
            let got = match db.query(q).unwrap() {
                crate::QueryResult::Select(r) => r.rows.len(),
                crate::QueryResult::Ask(yes) => usize::from(yes),
                other => panic!("{other:?}"),
            };
            assert_eq!(got, rows, "{q}");
            Pager::file_reads() - before
        };
        for (q, rows) in [
            ("SELECT * { ?s ?p ?o } LIMIT 1", 1),
            ("SELECT ?s { ?s <http://p> ?o } LIMIT 5", 5),
            (
                "SELECT ?s { ?s <http://p> ?o OPTIONAL { ?o <http://q> ?x } } LIMIT 5",
                5,
            ),
            (
                "SELECT ?s { ?s <http://p> ?o FILTER NOT EXISTS { ?s <http://q> ?x } } LIMIT 5",
                5,
            ),
        ] {
            let n = reads(q, rows);
            assert!(n < 60, "{n} pages read for {q}");
        }
        let all = reads(
            "SELECT (MAX(?o) AS ?m) { ?s <http://p> ?o FILTER(1 = 1) }",
            1,
        );
        assert!(all > 130, "{all} pages");
    }

    /// The entities with some predicate bits are listed once until the store
    /// changes, also when there are none; not while a transaction holds
    /// changes, and not kept when a read failed.
    #[test]
    fn entities_with_the_same_bits_are_listed_once() {
        use crate::signature::EdgeDir;
        let p = tmp("entities");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 5);
        let bits = |p: u32| {
            let mut bits = Signature::new();
            bits.encode_query_edge(Some(p), None, EdgeDir::Out);
            bits
        };
        let made = std::cell::Cell::new(0);
        let ask = |dt: &DiskTriples, p: u32, ids: &[u32]| {
            made.set(0);
            let set = dt.listed_entities(&bits(p), &mut || {
                made.set(made.get() + 1);
                ids.to_vec()
            });
            (set, made.get())
        };
        let (first, n) = ask(&dt, 1, &[3, 4]);
        assert_eq!((first.as_slice(), n), (&[3, 4][..], 1));
        let (again, n) = ask(&dt, 1, &[]);
        assert_eq!(n, 0);
        assert!(Arc::ptr_eq(&first, &again), "lent, not copied");
        // Whoever narrows a set that was lent narrows a copy.
        let mut narrowed = again;
        Arc::make_mut(&mut narrowed).clear();
        assert_eq!(ask(&dt, 1, &[]), (first, 0));
        // Other bits; and an empty set is kept, too.
        assert_eq!(ask(&dt, 2, &[]), (Arc::new(vec![]), 1));
        assert_eq!(ask(&dt, 2, &[9]), (Arc::new(vec![]), 0));
        // The changes of a transaction, and what it leaves behind.
        dt.begin().unwrap();
        assert_eq!(ask(&dt, 2, &[9]).1, 0, "no changes yet");
        assert!(dt.insert_triple(IdTriple::new(0, 2, 1)).unwrap());
        for _ in 0..2 {
            assert_eq!(ask(&dt, 2, &[900]), (Arc::new(vec![900]), 1));
        }
        dt.rollback();
        assert_eq!(ask(&dt, 2, &[9]), (Arc::new(vec![]), 0));
        dt.begin().unwrap();
        assert!(dt.insert_triple(IdTriple::new(0, 2, 1)).unwrap());
        dt.commit().unwrap();
        assert_eq!(ask(&dt, 2, &[900]), (Arc::new(vec![900]), 1));
        assert_eq!(ask(&dt, 2, &[]), (Arc::new(vec![900]), 0));
        // A set made while a read failed is neither kept nor unreported.
        let scope = ReadScope::enter();
        let set = dt.listed_entities(&bits(3), &mut || {
            note_read_error("no such page");
            vec![1]
        });
        assert_eq!(set.as_slice(), [1]);
        assert_eq!(scope.take_error().as_deref(), Some("no such page"));
        assert_eq!(ask(&dt, 3, &[1, 2]), (Arc::new(vec![1, 2]), 1));
    }

    /// The groups' sizes of a long predicate are counted once until the store
    /// changes; for a predicate that a transaction changed, each time.
    #[test]
    fn group_sizes_are_counted_once_until_the_store_changes() {
        let p = tmp("groups");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        for pred in [1, 2] {
            let all = (0..3000u32).map(|i| IdTriple::new(i, pred, i % 9));
            dt.insert_many(all).unwrap();
        }
        // The number of triples by the summary, and whether it was made.
        let ask = |dt: &DiskTriples, pred: u32| {
            let mut made = false;
            let counts = dt.group_counts(pred, GroupSide::Object, true, &mut || {
                made = true;
                let mut sizes = [0; 101];
                dt.with_so_by_p(pred, &mut |pairs| {
                    pairs.iter().for_each(|x| sizes[x.1 as usize] += 1)
                });
                let there = (0..).zip(sizes).filter(|x| x.1 > 0);
                let groups: Vec<Group> = there.map(|(key, n)| Group { first: 0, key, n }).collect();
                GroupCounts::of(&groups, true, &|| false)
            });
            let counts = counts.unwrap();
            let triples = counts.classes().iter().map(|c| c.size * c.groups);
            (triples.sum::<u32>(), made)
        };
        let twice = |dt: &DiskTriples, pred: u32| (ask(dt, pred), ask(dt, pred));
        assert_eq!(twice(&dt, 1), ((3000, true), (3000, false)));
        assert_eq!(twice(&dt, 2), ((3000, true), (3000, false)));
        // Any change of the store drops them.
        dt.insert_triple(IdTriple::new(0, 1, 100)).unwrap();
        assert_eq!(twice(&dt, 1), ((3001, true), (3001, false)));
        assert_eq!(twice(&dt, 2), ((3000, true), (3000, false)));
        // A transaction's are seen through it, and keep nothing.
        dt.begin().unwrap();
        assert_eq!(ask(&dt, 1), (3001, false));
        dt.remove_triple(IdTriple::new(0, 1, 100)).unwrap();
        assert_eq!(twice(&dt, 1), ((3000, true), (3000, true)));
        assert_eq!(ask(&dt, 2), (3000, false));
        dt.rollback();
        assert_eq!(ask(&dt, 1), (3001, false));
        dt.begin().unwrap();
        dt.remove_triple(IdTriple::new(0, 1, 100)).unwrap();
        assert_eq!(ask(&dt, 1), (3000, true));
        dt.commit().unwrap();
        assert_eq!(twice(&dt, 1), ((3000, true), (3000, false)));
    }

    /// A list costs what reading it takes the first time it is asked for, and
    /// less when it is asked for again and would be kept; nothing while it is
    /// held; and all of it again when it had to make room for another, or is
    /// too long, or too short, to be kept. After a write it starts afresh.
    #[test]
    fn a_list_asked_for_again_costs_less() {
        let p = tmp("price");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        let n = LIST_CACHE_MIN_LEN as u64;
        for i in 0..n as u32 {
            let e = dt.store.intern_entity(&format!("<m{i}>")).unwrap();
            dt.insert_triple(IdTriple::new(e, 1, 2)).unwrap();
        }
        let (first, again) = (Some(n * PAIR_READ_COST), Some(n * PAIR_READ_AGAIN_COST));
        let cost = |dt: &DiskTriples| dt.pair_list_cost(1);
        assert_eq!((cost(&dt), cost(&dt), cost(&dt)), (first, again, again));
        dt.with_so_by_p(1, &mut |pairs| assert_eq!(pairs.len() as u64, n));
        assert_eq!(cost(&dt), Some(0));
        // A longer one drops it: that it is asked for again says little now.
        let longest = (LIST_CACHE_BYTES - LIST_ENTRY_OVERHEAD) / 8;
        let long = CachedList::Pairs(vec![(0, 0); longest].into());
        dt.list_cache().put(dt.epoch(), ListKey::SoByP(9), long);
        assert_eq!((cost(&dt), cost(&dt)), (first, first));
        dt.with_so_by_p(1, &mut |_| ());
        assert_eq!(cost(&dt), Some(0));
        // After a write nobody has asked for anything.
        assert!(dt.insert_triple(IdTriple::new(3, 0, 1)).unwrap());
        assert_eq!((cost(&dt), cost(&dt)), (first, again));
        // Lists that are never kept.
        for pairs in [n - 1, longest as u64 + 1] {
            for _ in 0..2 {
                let cost = dt.list_cache().price(dt.epoch(), 7, pairs);
                assert_eq!(cost, pairs * PAIR_READ_COST, "{pairs} pairs");
            }
        }
        // In a transaction a predicate it does not touch costs the same.
        dt.with_so_by_p(1, &mut |_| ());
        dt.begin().unwrap();
        assert!(dt.insert_triple(IdTriple::new(2, 0, 1)).unwrap());
        assert_eq!(cost(&dt), Some(0));
        assert!(dt.insert_triple(IdTriple::new(2, 1, 1)).unwrap());
        assert_eq!(cost(&dt), Some(n * PAIR_READ_COST + 1));
        dt.rollback();
    }

    /// A list the cache holds is lent, as it is; asking for one it does not
    /// hold reads nothing, and leaves the list as dear as it was: also after
    /// a hundred times nobody has asked for its price. One that a transaction
    /// changed is not at hand, and none is after a write.
    #[test]
    fn asking_for_a_list_at_hand_has_no_effect() {
        let p = tmp("at_hand");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        let n = LIST_CACHE_MIN_LEN as u32;
        for i in 0..n {
            for pred in [1, 2] {
                dt.insert_triple(IdTriple::new(i, pred, 2)).unwrap();
            }
        }
        let lent = |dt: &DiskTriples, pred| {
            let mut list = None;
            let lent = dt.with_pairs_at_hand(pred, &mut |l| list = Some(l.to_vec()));
            assert_eq!(lent, list.is_some());
            list
        };
        for _ in 0..100 {
            assert_eq!(lent(&dt, 1), None);
        }
        assert_eq!(dt.list_cache().len(), 0, "nothing was read");
        let price = |dt: &DiskTriples| dt.pair_list_cost(1).unwrap() / u64::from(n);
        assert_eq!(price(&dt), PAIR_READ_COST);
        for _ in 0..100 {
            assert_eq!(lent(&dt, 1), None);
        }
        assert!(!dt.list_cache().accounts().wanted_again(dt.epoch(), 1));
        assert_eq!(price(&dt), PAIR_READ_AGAIN_COST);
        dt.with_so_by_p(1, &mut |_| ());
        assert_eq!(lent(&dt, 1), Some(dt.so_by_p(1)));
        assert_eq!(lent(&dt, 2), None);
        // It is in use: another one makes room for the next.
        dt.with_so_by_p(2, &mut |_| ());
        assert!(lent(&dt, 1).is_some());
        let rest = (LIST_CACHE_BYTES - 2 * LIST_ENTRY_OVERHEAD) / 8 - n as usize;
        let long = CachedList::Pairs(vec![(0, 0); rest].into());
        dt.list_cache().put(dt.epoch(), ListKey::SoByP(9), long);
        assert_eq!((lent(&dt, 1).is_some(), lent(&dt, 2)), (true, None));

        dt.begin().unwrap();
        assert!(dt.insert_triple(IdTriple::new(2, 2, 1)).unwrap());
        assert!(lent(&dt, 1).is_some(), "of a predicate it does not touch");
        assert!(dt.insert_triple(IdTriple::new(2, 1, 1)).unwrap());
        assert_eq!(lent(&dt, 1), None);
        dt.rollback();
        assert!(dt.insert_triple(IdTriple::new(2, 2, 1)).unwrap());
        assert_eq!(lent(&dt, 1), None);
    }

    /// A list read in place of lookups is kept where there is room, and else
    /// makes the others go once, when it is asked for again: a reader that
    /// takes turns with others leaves them theirs from then on.
    #[test]
    fn a_list_read_for_lookups_drops_others_once() {
        let p = tmp("for_lookups");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 4);
        for i in 0..LIST_CACHE_MIN_LEN as u32 {
            for pred in [1, 2] {
                dt.insert_triple(IdTriple::new(i, pred, 2)).unwrap();
            }
        }
        let price = |pred| dt.pair_list_cost(pred).unwrap() / dt.count_so_by_p(pred);
        // A step: it asks for the price, and takes the list.
        let step = |pred| {
            let cost = price(pred);
            let mut pairs = 0;
            dt.with_so_by_p_for_lookups(pred, &mut |l| pairs = l.len());
            assert_eq!(pairs as u64, dt.count_so_by_p(pred));
            cost
        };
        // Everything another reader wants, but for `free` bytes.
        let fill = |free: usize| {
            let long = (LIST_CACHE_BYTES - LIST_ENTRY_OVERHEAD - free) / 8;
            let long = CachedList::Pairs(vec![(0, 0); long].into());
            dt.list_cache().put(dt.epoch(), ListKey::SoByP(9), long);
        };
        assert_eq!((step(1), step(1)), (PAIR_READ_COST, 0), "there is room");
        fill(8);
        let other = || dt.list_cache().holds(&ListKey::SoByP(9));
        assert_eq!(step(2), PAIR_READ_COST);
        assert!(other(), "a list wanted for the first time drops none");
        assert_eq!((step(2), other()), (PAIR_READ_AGAIN_COST, false));
        assert_eq!(step(2), 0);
        fill(8);
        for pred in [1, 2, 1, 2] {
            assert_eq!((step(pred), other()), (PAIR_READ_COST, true));
        }
        // A reader that has no other way gets its place each time.
        dt.with_so_by_p(1, &mut |_| ());
        assert_eq!((step(1), other()), (0, false));
        assert_eq!((step(2), step(2)), (PAIR_READ_COST, 0), "room again");
    }

    /// The triples by object: the tree is searched for the first one and for
    /// ones far off, not for the ones that follow; a predicate that a
    /// transaction changed, and a broken store, have none.
    #[test]
    fn a_walk_by_object_searches_for_far_triples_only() {
        let p = tmp("by_object");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 1);
        let mut want: Vec<(u32, u32)> = Vec::new();
        for o in 0..100 {
            for s in 0..100 {
                want.push((o, s));
                dt.insert_triple(IdTriple::new(s, 5, o)).unwrap();
            }
            dt.insert_triple(IdTriple::new(o, 4, 1)).unwrap();
            dt.insert_triple(IdTriple::new(o, 6, 1)).unwrap();
        }
        let scope = ReadScope::enter();
        // (Some 200 keys fit in a leaf. The first batches are shorter, so a
        // step may lead past the rest of one's leaf.)
        for (step, most) in [(1, 1), (7, 3), (5000, 2)] {
            let mut walk = PosOrder::new(&dt.store, 5);
            for &t in want.iter().step_by(step) {
                assert_eq!(walk.seek(t), Some(t));
            }
            assert!(walk.searches <= most, "every {step}th: {}", walk.searches);
            assert_eq!(walk.seek((100, 0)), None);
        }
        // After a stretch read leaf by leaf the ones up to a far triple are
        // not, but for one.
        let mut walk = PosOrder::new(&dt.store, 5);
        for &t in &want[..2000] {
            assert_eq!(walk.seek(t), Some(t));
        }
        let read = walk.batches;
        assert_eq!(walk.seek(want[9000]), Some(want[9000]));
        assert!(walk.searches <= 2 && walk.batches - read <= 2);
        let mut walk = dt.by_object(4).unwrap();
        assert_eq!(walk.seek((1, 98)), Some((1, 98)));
        assert_eq!(walk.seek((1, 100)), None);
        assert_eq!(walk.seek((u32::MAX, u32::MAX)), None);
        assert_eq!(dt.by_object(7).unwrap().seek((0, 0)), None);
        drop(walk);
        assert_eq!(scope.take_error(), None);

        dt.begin().unwrap();
        assert!(dt.by_object(5).is_some());
        assert!(dt.insert_triple(IdTriple::new(1, 5, 1000)).unwrap());
        assert!(dt.by_object(5).is_none() && dt.by_object(4).is_some());
        dt.rollback();
        assert!(dt.by_object(5).is_some());
        dt.debug_fail_next_write();
        assert!(dt.insert_triple(IdTriple::new(0, 0, 1)).is_err());
        assert!(dt.by_object(5).is_none(), "a broken store");
    }

    #[test]
    fn broken_reads_fail_the_scope() {
        let p = tmp("broken");
        let mut dt = seeded(&p, 4);
        dt.debug_fail_next_write();
        assert!(dt.insert_triple(IdTriple::new(0, 0, 1)).is_err());
        assert!(dt.broken().is_some());
        let scope = ReadScope::enter();
        assert!(dt.po_by_s(0).is_empty());
        assert!(dt.has_subject(0), "has_* answer true when in doubt");
        assert!(scope.take_error().unwrap().contains("broken"));
        drop(dt);
        cleanup(&p);
    }

    // ---- review C-1 (durability#1, disk#1): the broken state is the pager's
    // ---- failed state; nothing writes through a broken store

    /// Removes a test's store file and its logs when dropped, also when the
    /// test fails.
    struct Files(std::path::PathBuf);

    impl Drop for Files {
        fn drop(&mut self) {
            cleanup(&self.0);
            let mut staged = wal_of(&self.0).into_os_string();
            staged.push(".tmp");
            let _ = std::fs::remove_file(staged);
        }
    }

    fn wal_of(p: &Path) -> std::path::PathBuf {
        let mut wal = p.as_os_str().to_owned();
        wal.push(".wal");
        wal.into()
    }

    #[test]
    fn a_commit_point_that_fails_mid_apply_breaks_the_store_and_a_reopen_replays_it() {
        use super::super::pager::failpoints;
        let p = tmp("fail_apply_cp");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 8);
        assert!(dt.insert_triple(IdTriple::new(0, 1, 2)).unwrap());
        dt.commit_point().unwrap();
        let n = dt
            .insert_many((1..6).map(|i| IdTriple::new(i, 1, i + 1)))
            .unwrap();
        assert_eq!(n, 5);
        assert_eq!(dt.unsynced_writes(), 5);
        {
            let _fp = failpoints::fail_apply_after(2);
            let e = dt.commit_point().unwrap_err();
            assert!(matches!(e, GStoreError::StorageFailed(_)), "{e}");
        }
        assert!(dt.broken().is_some());
        let pager = dt.store.shared_pager();
        assert!(pager.read().unwrap().failure().is_some());
        assert_eq!(dt.unsynced_writes(), 5, "reported, not reset");
        let e = dt.insert_triple(IdTriple::new(7, 1, 7)).unwrap_err();
        assert!(e.to_string().contains("broken"), "{e}");
        assert!(dt.commit_point().is_err());
        let file = std::fs::read(&p).unwrap();
        let log = std::fs::read(wal_of(&p)).unwrap();
        drop(dt);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            file,
            "a broken store's drop writes nothing"
        );
        assert_eq!(std::fs::read(wal_of(&p)).unwrap(), log);
        drop(pager);
        // The complete log is replayed: the failed batch whole.
        let dt = DiskTriples::open(&p, 64).unwrap();
        assert!(dt.broken().is_none());
        assert_eq!(dt.triple_count(), 6);
        drop(dt);
        cleanup(&p);
    }

    #[test]
    fn a_commit_point_whose_log_could_not_be_written_breaks_the_store_and_loses_the_batch() {
        use super::super::pager::failpoints;
        let p = tmp("fail_wal_cp");
        let _files = Files(p.clone());
        let mut dt = seeded(&p, 8);
        assert!(dt.insert_triple(IdTriple::new(0, 1, 2)).unwrap());
        dt.commit_point().unwrap();
        assert!(dt.insert_triple(IdTriple::new(3, 1, 4)).unwrap());
        {
            let _fp = failpoints::fail_wal_write_after(100);
            assert!(dt.commit_point().is_err());
        }
        // The pager itself could retry, but the store broke and fails it.
        assert!(dt.broken().is_some());
        let pager = dt.store.shared_pager();
        assert!(pager.read().unwrap().failure().is_some());
        drop(dt);
        drop(pager);
        assert!(!wal_of(&p).exists());
        let dt = DiskTriples::open(&p, 64).unwrap();
        assert_eq!(dt.triple_count(), 1, "the batch never got a log: absent");
        drop(dt);
        cleanup(&p);
    }

    #[test]
    fn a_failed_dictionary_commit_breaks_the_store_sharing_its_pager() {
        // Review disk#1: a commit made by the dictionary (ending a term
        // write that outgrew the page cache) used to fail without breaking
        // the triple store, whose drop then committed again.
        use super::super::disk_dict::DiskDict;
        use super::super::pager::failpoints;
        use crate::dict::DiskTermSource;
        let p = tmp("fail_dict_commit");
        let _files = Files(p.clone());
        let mut ds = DiskStore::open(&p, 8).unwrap();
        ds.intern_entity("<e0>").unwrap();
        ds.flush().unwrap();
        let dt = DiskTriples::new(ds).unwrap();
        let dict = DiskDict::open_shared(dt.shared_pager().unwrap())
            .unwrap()
            .with_write_check(dt.write_check())
            .writable();
        let failed = {
            let _fp = failpoints::fail_apply_after(1);
            (0..20_000)
                .map(|i| dict.intern(Space::Entity, &format!("<http://ex/term/{i}>")))
                .find_map(Result::err)
                .expect("some term write commits the cache")
        };
        assert!(matches!(failed, GStoreError::StorageFailed(_)), "{failed}");
        assert!(dt.broken().is_some(), "routed to the triple store");
        assert!(dict.intern(Space::Entity, "<http://ex/after>").is_err());
        assert!(dt.commit_point().is_err());
        drop((dict, dt));
        // The failed commit's log is complete: the reopen replays it and the
        // file is consistent.
        let ds = DiskStore::open(&p, 64).unwrap();
        let eager = ds.dictionary().unwrap();
        assert_eq!(eager.entity_id("<e0>"), Some(0));
        assert_eq!(eager.entity_id("<http://ex/term/0>"), Some(1));
        drop(ds);
        cleanup(&p);
    }

    #[test]
    fn a_dictionary_commit_whose_log_could_not_be_written_breaks_the_store_sharing_its_pager() {
        // Review disk#1, the half the pager cannot see by itself: a
        // dictionary commit that fails before its log got its name leaves
        // the pager retryable, but the term's pages stay applied in the
        // cache while the dictionary's roots and caches do not know them.
        // Unless the dictionary fails the shared pager, the triple store
        // stays healthy and its next commit point writes those pages.
        use super::super::disk_dict::DiskDict;
        use super::super::pager::failpoints;
        use crate::dict::DiskTermSource;
        let p = tmp("fail_dict_wal");
        let _files = Files(p.clone());
        let mut ds = DiskStore::open(&p, 8).unwrap();
        ds.intern_entity("<e0>").unwrap();
        ds.flush().unwrap();
        let dt = DiskTriples::new(ds).unwrap();
        let pager = dt.shared_pager().unwrap();
        let dict = DiskDict::open_shared(Arc::clone(&pager))
            .unwrap()
            .with_write_check(dt.write_check())
            .writable();
        let failed = {
            let _fp = failpoints::fail_wal_write_after(100);
            (0..20_000)
                .map(|i| dict.intern(Space::Entity, &format!("<http://ex/term/{i}>")))
                .find_map(Result::err)
                .expect("some term write commits the cache")
        };
        assert!(matches!(failed, GStoreError::StorageFailed(_)), "{failed}");
        assert!(dt.broken().is_some(), "routed to the triple store");
        assert!(pager.read().unwrap().failure().is_some());
        assert!(dict.intern(Space::Entity, "<http://ex/after>").is_err());
        assert!(dt.commit_point().is_err());
        drop((dict, dt, pager));
        // Nothing after the last commit reached the file, and no log exists.
        assert!(!wal_of(&p).exists());
        let ds = DiskStore::open(&p, 64).unwrap();
        let eager = ds.dictionary().unwrap();
        assert_eq!(eager.entity_id("<e0>"), Some(0));
        assert_eq!(eager.entity_id("<http://ex/term/0>"), None);
        drop(ds);
        cleanup(&p);
    }
}
