//! A disk-backed triple store + dictionary built from B+ trees.
//!
//! Mirrors gStore's `KVstore`: the dictionary trees (`entity2id`/`literal2id`/
//! `predicate2id` and their inverses) plus the triple value indexes. Triples are
//! held in three ordered B+ trees — SPO, POS, OSP — with 12-byte composite keys
//! (big-endian `subject|predicate|object` in each ordering). Prefix range scans
//! over these orderings answer every access pattern, exactly as the in-memory
//! [`crate::store::TripleStore`] does, but entirely from disk through the page
//! cache. Data persists and reopens.
//!
//! Named graphs live in a fourth B+ tree, GSPO, keyed by the 16-byte
//! `graph|subject|predicate|object` quad (the graph IRI is an entity id), so a
//! database's named graphs persist in the same `kvstore.kv` file, under the same
//! WAL-protected flush, as its default graph.
//!
//! The store also carries a *VS-tree staleness* flag in its header: every
//! default-graph mutation sets it, in the same pager commit as the mutated pages,
//! so a `vstree.kv` signature index built beside the store is known to be out of
//! date after any update that reached disk (see [`DiskStore::vstree_stale`]).
//! Every header slot is assigned in the [`format`](super::format) registry.
//!
//! ## Reads
//! The fallible `try_*` methods mirror every [`TripleSource`] method and return
//! `io::Result`: they decode keys straight out of the cached pages (no per-key
//! allocation) into the output vectors, **in the C1 contract order** of the
//! trait (`po_by_s` → `(p,o)`, `ps_by_o` → `(p,s)`, `so_by_p` → `(s,o)`, all
//! sorted; the id lists ascending; `iter_all` in `(p,s,o)` order) — the same
//! order [`TripleStore`] produces, so plans and solution order do not depend on
//! the backend. The infallible [`TripleSource`] impl delegates to them and
//! turns a read error into an empty answer (a test-only convenience; the
//! database layer reports read errors per query). Exact counts (`count_*`,
//! `distinct_p_of_*`, `has_*`) never materialize a range.
//!
//! ## Writes
//! Every logical write — interning a term, inserting or deleting a triple or a
//! quad, and the key-level wrappers that do both — runs in **one** pager
//! operation bracket while holding the pager write lock for its whole duration
//! (see [`PagerOp`]): no commit can contain half of it, and an error midway
//! rolls the whole operation back (pages, header, and this struct's counters).
//! So a crash can no longer leave the three indexes disagreeing about a triple,
//! or a term in `entity2id` whose id the count root does not cover (which would
//! later be handed out twice).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::slice;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};

use crate::dict::{Dictionary, DiskTermSource, Space};
use crate::error::{GStoreError, Result};
use crate::model::id::{is_literal_id, EntityLiteralId, PredId, LITERAL_FIRST_ID};
use crate::model::{IdTriple, Term, Triple};
use crate::parser::nquads::Quad;
use crate::parser::{import, sparql};
use crate::query::{Evaluator, QueryResult};
use crate::store::list_account::Walk;
use crate::store::list_cache::LIST_CACHE_MIN_LEN;
use crate::store::list_making::Making;
use crate::store::read_scope::ReadScope;
use crate::store::{MutableStore, ObjectCounts, ObjectRun, PairVisitor, TripleSource, TripleStore};

use super::bptree::{be32, check_entries, BTree, KeyEntry, LeafCursor, Reach};
use super::disk_dict::{self, DiskDict};
use super::disk_triples::DiskSource;
use super::format::{
    ENTITY2ID, GSPO, ID2ENTITY, ID2LITERAL, ID2PREDICATE, LITERAL2ID, OSP, POS, PREDICATE2ID,
    PRED_STATS, ROOT_COMPACTED, ROOT_DISTINCT_OBJ, ROOT_DISTINCT_SUBJ, ROOT_ENTITY_COUNT,
    ROOT_LITERAL_COUNT, ROOT_PRED_COUNT, ROOT_QUAD_COUNT, ROOT_TRIPLE_COUNT, ROOT_VSTREE_STALE,
    SP2O_VLIST, SPO,
};
use super::ivarray::{self, IvArray};
use super::overflow;
use super::pager::{Pager, PagerOp, PAGE_SIZE};
use super::vlist;

/// Bytes of a per-predicate stats record (`num`, `distinct_subj`, `distinct_obj`).
pub(crate) const PRED_STAT_LEN: usize = 12;

/// Upper bound on a VList value stored *inline* in a B+tree leaf page. A
/// `(sub, pred)` group whose delta+varint encoding fits within this is stored
/// inline (tag byte + bytes); a larger one spills into an [`overflow`] page
/// chain and the leaf keeps only a small head-pointer record. This is gStore's
/// VList split between in-tree short lists and the separate large-block file.
const MAX_INLINE_VLIST_BYTES: usize = PAGE_SIZE / 2;

/// First byte of a `sp2o_vlist` value: the encoded VList is stored inline,
/// directly following this tag.
const INLINE_TAG: u8 = 0;
/// First byte of a `sp2o_vlist` value: the encoded VList lives in an [`overflow`]
/// page chain. The record is `[OVERFLOW_TAG][head: u32 le][byte_len: u32 le]`.
const OVERFLOW_TAG: u8 = 1;

/// A per-predicate statistics record: `(num, distinct_subj, distinct_obj)`.
type PredStat = (u32, u32, u32);

/// A per-predicate triple count of `u32::MAX` is saturated: the record is a
/// `u32` on disk (no format change, D7), so the count stops there — "at
/// least this many", an unknown count — instead of wrapping to 0, which made
/// the predicate look absent (review gap-accel-soundness#4, bulkcli#14). A
/// delete leaves a saturated count where it is;
/// [`rebuild_stats`](DiskStore::rebuild_stats) recounts.
fn count_up(n: u32) -> u32 {
    n.saturating_add(1)
}

/// One triple fewer; a saturated count stays saturated (see [`count_up`]).
fn count_down(n: u32) -> u32 {
    if n == u32::MAX {
        n
    } else {
        n.saturating_sub(1)
    }
}

/// The in-memory counters a write operation may change, restored if it fails.
#[derive(Clone, Copy)]
struct Counters {
    triple_count: u64,
    entity_count: u32,
    literal_count: u32,
    pred_count: u32,
    distinct_subj: u32,
    distinct_obj: u32,
    quad_count: u64,
    vstree_stale: bool,
    compacted: bool,
    nonempty_preds: usize,
    stats_len: usize,
}

/// A disk-backed gStore database (dictionary + six-way triple index).
pub struct DiskStore {
    /// `Arc<RwLock<_>>` (not `RefCell`) so the out-of-core [`DiskDict`] can share
    /// the very same pager/page-cache, and so the type stays `Send`-able. The
    /// `RwLock` lets many readers resolve pages concurrently — every read path
    /// takes `.read()` and the [`Pager`]'s `read_page_shared(&self)` only
    /// briefly latches its internal cache — while every logical write holds
    /// `.write()` for its whole operation.
    pager: Arc<RwLock<Pager>>,
    spo: BTree,
    pos: BTree,
    osp: BTree,
    entity2id: BTree,
    literal2id: BTree,
    predicate2id: BTree,
    // Reverse (id → string) stores are *integer-keyed*, so they use the dense
    // [`IvArray`] (gStore's IVArray/ISArray) instead of the generic B+ tree.
    id2entity: IvArray,
    id2literal: IvArray,
    id2predicate: IvArray,
    /// Optional VList-compressed `(sub, pred) → objects` index (gStore's value
    /// list). Built by [`compact`](DiskStore::compact); read by `o_by_sp`
    /// when [`compacted`](Self::compacted) is set.
    sp2o_vlist: BTree,
    /// Named-graph quads, keyed `graph|sub|pred|obj` (all big-endian ids).
    gspo: BTree,
    quad_count: u64,
    /// Whether a default-graph mutation happened since the VS-tree file beside
    /// this store was last rebuilt (persisted in [`ROOT_VSTREE_STALE`]).
    vstree_stale: bool,
    /// Maintained per-predicate statistics (gStore `pre2num`/`pre2sub`/`pre2obj`),
    /// an integer-keyed dense [`IvArray`] of fixed 12-byte counter records. Kept
    /// current on every insert/delete.
    pred_stats: IvArray,
    /// In-memory mirror of `pred_stats` (index = predicate id), loaded at open
    /// in `O(P)` and maintained with it, so the optimizer's `pred_card` /
    /// `pred_distinct_subj` / `pred_distinct_obj` read no page at all.
    stats: Vec<PredStat>,
    /// Predicates with at least one triple (exact `num_predicates`).
    nonempty_preds: usize,
    /// `(pred, previous record)` for each mirror entry the current write
    /// operation changed (to undo a failed operation).
    stats_undo: Vec<(PredId, PredStat)>,
    triple_count: u64,
    entity_count: u32,
    literal_count: u32,
    pred_count: u32,
    /// Exact distinct-subject / distinct-object counts, maintained on
    /// insert/delete via cheap B+tree prefix-existence probes (no per-entity
    /// storage — literal object ids are too large for a dense array). Persisted in
    /// [`ROOT_DISTINCT_SUBJ`] / [`ROOT_DISTINCT_OBJ`].
    distinct_subj: u32,
    distinct_obj: u32,
    /// Whether the VList index is current. Set by `compact`, cleared by any write
    /// (so reads always fall back to the authoritative SPO scan when stale).
    compacted: bool,
    /// Lazily built out-of-core dictionary, reused across queries so its
    /// materialized-string cache (and thus its leak) stays bounded by the set of
    /// terms ever touched. Invalidated on any write (counts may have changed).
    /// A `Mutex` (not `RefCell`) so `DiskStore` stays `Sync` and many threads can
    /// share it via `Arc` and read concurrently.
    disk_dict: Mutex<Option<(Arc<DiskDict>, u64)>>,
    /// A view created by [`from_shared_pager`](Self::from_shared_pager): every
    /// write (and commit) is refused.
    read_only: bool,
    /// This instance's identity for the per-thread [`SpoRun`] (unique per
    /// process: a view built later at the same address never matches).
    instance: u64,
    /// Bumped by every write operation and refresh: a cached [`SpoRun`] of an
    /// older version is not used.
    version: AtomicU64,
    /// The statistics were rebuilt when the store was opened (a file
    /// written before they were maintained) and are not flushed yet.
    stats_rebuilt: bool,
    /// The terms the named-graph quads use (see [`QuadRefs`]): built from
    /// `GSPO` by the first [`free_key`](Self::free_key) that needs it, kept
    /// current by every quad write after, dropped when a write operation
    /// fails or the store is refreshed (and built again on demand).
    quad_refs: Option<QuadRefs>,
}

/// Reference counts of the terms named-graph quads use (review disk#3):
/// `GSPO` is keyed graph-first, so whether a term is some quad's subject,
/// predicate or object cannot be answered by a prefix probe.
#[derive(Default)]
struct QuadRefs {
    /// Graph IRIs, subjects and objects (entity and literal ids: their
    /// ranges are disjoint), with the number of quad positions each fills.
    nodes: HashMap<u32, u32>,
    /// Predicates, likewise.
    preds: HashMap<u32, u32>,
}

impl QuadRefs {
    fn change(map: &mut HashMap<u32, u32>, id: u32, add: bool) {
        if add {
            *map.entry(id).or_insert(0) += 1;
        } else if let Some(n) = map.get_mut(&id) {
            *n -= 1;
            if *n == 0 {
                map.remove(&id);
            }
        }
    }

    /// Count (`add`) or uncount the terms of the quad `(g, t)`.
    fn quad(&mut self, g: EntityLiteralId, t: IdTriple, add: bool) {
        for node in [g, t.sub, t.obj] {
            QuadRefs::change(&mut self.nodes, node, add);
        }
        QuadRefs::change(&mut self.preds, t.pred, add);
    }

    /// Whether a quad uses the term `id` of `space`.
    fn references(&self, space: Space, id: u32) -> bool {
        match space {
            Space::Predicate => self.preds.contains_key(&id),
            Space::Entity | Space::Literal => self.nodes.contains_key(&id),
        }
    }
}

/// Source of [`DiskStore::instance`] ids.
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// A key of the SPO tree as ids.
type SpoKey = (u32, u32, u32);

/// Where a [`SpoWalk`]'s cursor stands: every key below the bound has been
/// passed, and the cursor's next entry is the smallest key at or above it.
#[derive(Clone, Copy)]
enum Floor {
    /// Keys `< k` are behind the cursor.
    AtLeast(SpoKey),
    /// Keys `<= k` are behind the cursor.
    After(SpoKey),
}

impl Floor {
    /// Whether the cursor can serve a read starting at `lo` (nothing at or
    /// above `lo` is behind it).
    fn admits(self, lo: SpoKey) -> bool {
        match self {
            Floor::AtLeast(k) => lo >= k,
            Floor::After(k) => lo > k,
        }
    }
}

/// A forward cursor over the SPO tree kept per thread, so point reads of the
/// default graph (`exists`, `o_by_sp`, `po_by_s`) in ascending key order —
/// the query engine probes its sorted candidates that way — step a few
/// entries forward instead of descending the tree for each read. A read
/// behind the cursor, or one more than [`SPO_WALK_STEPS`] entries ahead,
/// starts a fresh cursor (one descent, as a read without it). A locality
/// score follows the recent reads (a step-forward read raises it, a fresh
/// cursor lowers it): while it is low the reads skip stepping and start
/// fresh cursors at once, trying a step every [`SPO_WALK_RETRY`]th read, so
/// a thread whose access pattern turns local again picks stepping up within
/// a few dozen reads. Valid for one store instance and version, and for one
/// [write generation](Pager::write_generation) of the pager: the cursor holds
/// a copy of its leaf and the link to the next one, which a write through
/// any store sharing the pager (a read-only view's writer) makes stale.
#[derive(Default)]
struct SpoWalk {
    instance: u64,
    version: u64,
    pager_gen: u64,
    cursor: Option<LeafCursor>,
    floor: Option<Floor>,
    /// The cursor's next entry (`None`: at the end of the tree).
    next: Option<SpoKey>,
    /// Recent locality, `0..=SPO_WALK_SCORE_MAX`.
    score: u32,
    /// Reads since the score fell low (for the retries).
    reads: u32,
}

/// How many entries a [`SpoWalk`] steps forward before it gives up and
/// starts a fresh cursor.
const SPO_WALK_STEPS: u32 = 48;
/// While the locality score is low, a read tries stepping every this-many'th time.
const SPO_WALK_RETRY: u32 = 16;
/// The locality score's ceiling, what a step-forward read adds and what a
/// fresh cursor takes away; stepping is tried while it is at least
/// [`SPO_WALK_SCORE_ON`].
const SPO_WALK_SCORE_MAX: u32 = 256;
const SPO_WALK_HIT: u32 = 32;
const SPO_WALK_MISS: u32 = 16;
const SPO_WALK_SCORE_ON: u32 = 48;

/// What a pair of a predicate's list costs in the unit of
/// [`TripleSource::pair_list_cost`]: the key is read from the POS range, the
/// pair copied out and sorted by subject. Measured, a pair took a third of
/// the time of a lookup where the subjects are neighbours, whose keys the
/// [`SpoWalk`] steps over, and an eighth or less where each one is a descent
/// of its own.
pub(crate) const PAIR_READ_COST: u64 = 20;

/// What of that a list costs its reader at least while look-ups alone have paid
/// for it. One takes about a microsecond when its page is in memory: a query
/// that needs few of them would pay for a list of millions of pairs by its
/// fourth to sixth run, and that run would take several times as long as the
/// others to spare the ones after it little. (When they have paid all of it, they
/// [make it in pieces](crate::store::list_cache).)
pub(crate) const PAIR_LEFT_COST: u64 = 8;

/// What [`DiskStore::try_walk_so_by_p`] spends, in the same unit (measured
/// against the read of a list whose pages are cached): a search of the tree
/// for a subject; a step to one in the leaf at hand; and a pair.
const WALK_SEEK_COST: u64 = 320;
const WALK_STEP_COST: u64 = 80;
const WALK_PAIR_COST: u64 = 10;
/// A page that was not in the page cache costs what the pairs on a page of
/// the list do, so a walk never reads much more of the file than the list
/// it stands for — which lies in one piece there, and the walk's pages do
/// not.
const WALK_PAGE_COST: u64 = PAGE_SIZE as u64 / 18 * PAIR_READ_COST;
/// How many steps a walk makes between two looks at the cancel flag.
const WALK_POLL: u64 = 1024;
/// The most objects of one subject a walk reads before it visits them.
const WALK_RUN: usize = 1024;
/// After how many steps without a pair a walk looks where the subjects of its
/// predicate may start.
const WALK_LOST: u64 = 256;

/// How far a walk over a predicate's pairs went
/// ([`DiskStore::try_walk_so_by_p`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkEnd {
    /// The visitor broke, or the scan was cancelled.
    Stopped,
    /// Every pair was visited.
    Done,
    /// The budget ran out, or will before the first pair; the last pair
    /// visited, if any.
    Cut(Option<(EntityLiteralId, EntityLiteralId)>),
}

thread_local! {
    static SPO_WALK: RefCell<SpoWalk> = RefCell::new(SpoWalk::default());
}

/// The next SPO entry of `cursor` as ids.
fn next_spo(cursor: &mut LeafCursor, pager: &Pager) -> Result<Option<SpoKey>> {
    match cursor.next_entry(pager)? {
        None => Ok(None),
        Some((k, _)) if k.len() == 12 => Ok(Some((id_at(k, 0), id_at(k, 4), id_at(k, 8)))),
        Some(_) => Err(malformed("an index key has the wrong length")),
    }
}

impl SpoWalk {
    /// Collect the keys in `[lo, hi]` into `out`, stepping the cursor forward
    /// when it stands at most [`SPO_WALK_STEPS`] entries before `lo` (and
    /// `try_step`), else from a fresh cursor at `lo`.
    fn collect(
        &mut self,
        tree: &BTree,
        pager: &Pager,
        lo: SpoKey,
        hi: SpoKey,
        try_step: bool,
        out: &mut Vec<SpoKey>,
    ) -> Result<bool> {
        let mut stepped = false;
        // Taken out while in use: a read error leaves no cursor behind.
        let mut cursor = self.cursor.take();
        if let (true, Some(c), Some(floor)) = (try_step, cursor.as_mut(), self.floor) {
            if floor.admits(lo) {
                let mut steps = 0;
                loop {
                    match self.next {
                        Some(k) if k < lo && steps < SPO_WALK_STEPS => {
                            steps += 1;
                            self.next = next_spo(c, pager)?;
                            self.floor = Some(Floor::After(k));
                        }
                        Some(k) if k < lo => break,
                        _ => {
                            stepped = true;
                            break;
                        }
                    }
                }
            }
        }
        let mut c = match (stepped, cursor) {
            (true, Some(c)) => c,
            _ => {
                let mut c = tree.cursor_ge(pager, &key3(lo.0, lo.1, lo.2))?;
                self.next = next_spo(&mut c, pager)?;
                self.floor = Some(Floor::AtLeast(lo));
                c
            }
        };
        while let Some(k) = self.next.filter(|&k| k <= hi) {
            out.push(k);
            self.next = next_spo(&mut c, pager)?;
            self.floor = Some(Floor::After(k));
        }
        self.cursor = Some(c);
        Ok(stepped)
    }
}

/// A store read error as an `io::Error` (I/O errors keep their kind; anything
/// else, such as a malformed page, is `InvalidData`).
fn to_io(e: GStoreError) -> io::Error {
    match e {
        GStoreError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

fn io<T>(r: Result<T>) -> io::Result<T> {
    r.map_err(to_io)
}

fn malformed(what: &str) -> GStoreError {
    GStoreError::Database(format!("corrupt kvstore: {what}"))
}

/// The big-endian `u32` at byte `i` of a key whose length was checked.
#[inline]
fn id_at(k: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([k[i], k[i + 1], k[i + 2], k[i + 3]])
}

/// Decode a 4-byte big-endian id value of a dictionary tree.
fn id_value(v: &[u8]) -> Result<u32> {
    <[u8; 4]>::try_from(v)
        .map(u32::from_be_bytes)
        .map_err(|_| malformed("dictionary value is not a 4-byte id"))
}

/// Look `key` up in a `*2id` tree.
fn lookup_id(tree: &BTree, pager: &Pager, key: &[u8]) -> Result<Option<u32>> {
    tree.get_with(pager, key, id_value)?.transpose()
}

/// Visit the keys of `tree` under `prefix`, each checked to be `len` bytes.
fn scan_keys(
    tree: &BTree,
    pager: &Pager,
    prefix: &[u8],
    len: usize,
    mut f: impl FnMut(&[u8]),
) -> Result<()> {
    let mut bad = false;
    tree.scan_prefix_with(pager, prefix, |k, _| {
        if k.len() != len {
            bad = true;
            return ControlFlow::Break(());
        }
        f(k);
        ControlFlow::Continue(())
    })?;
    if bad {
        return Err(malformed("an index key has the wrong length"));
    }
    Ok(())
}

impl DiskStore {
    /// Open (or create) a disk store at `path` with a `cache_pages`-page cache.
    ///
    /// An existing file keeps the format its header records — version 1
    /// without a free-id list, version 2 with one — whatever the process's
    /// id-reclamation policy; only [`enable_reclaim`](Self::enable_reclaim)
    /// upgrades it. A store *created* here (an empty or missing file) takes
    /// the format of the process's default open options
    /// ([`OpenOptions::free_ids_if_new`](crate::db::OpenOptions::free_ids_if_new)
    /// of [`default_open_options`](crate::db::default_open_options): with id
    /// reclamation on — the default — a free-id list, feature `FREE_IDS`, a
    /// version-2 file that binaries older than Phase 6 refuse; with
    /// `GSTORE_ID_RECLAIM=off` a version-1 file). [`open_with`](Self::open_with)
    /// chooses explicitly (review disk#8 / design#6).
    pub fn open<P: AsRef<Path>>(path: P, cache_pages: usize) -> Result<DiskStore> {
        let free_ids = crate::db::default_open_options().free_ids_if_new;
        DiskStore::open_with(path, cache_pages, free_ids)
    }

    /// [`open`](Self::open), choosing whether a store *created* here keeps a
    /// free-id list (an existing file keeps its header's format).
    pub fn open_with<P: AsRef<Path>>(
        path: P,
        cache_pages: usize,
        free_ids_if_new: bool,
    ) -> Result<DiskStore> {
        let path = path.as_ref();
        let fresh = std::fs::metadata(path).map_or(true, |m| m.len() == 0)
            && !Pager::wal_path(path).exists();
        let mut pager = Pager::open(path, cache_pages)?;
        if fresh && free_ids_if_new {
            disk_dict::enable_free_ids(&mut pager)?;
        }
        // A file written before the maintained statistics existed has triples but
        // no `pred_stats` array (its root slot is still zero). Detect that and
        // rebuild the stats once, so an old on-disk database still gets O(1)
        // optimizer statistics. A store built by current code always has a
        // non-zero `pred_stats` root once it holds a triple, so this never fires
        // on the normal build→reopen path.
        let needs_rebuild = pager.root(ROOT_TRIPLE_COUNT) > 0 && pager.root(PRED_STATS) == 0;
        let mut store = DiskStore::with_pager(Arc::new(RwLock::new(pager)), false)?;
        if needs_rebuild {
            store.rebuild_stats()?;
            store.stats_rebuilt = true;
        }
        Ok(store)
    }

    /// Whether [`open`](Self::open) rebuilt the statistics of a file written
    /// before they were maintained: they are in the page cache only until
    /// the next commit, and every open rebuilds them again (a pass over all
    /// triples) until one is made — a [`DiskTriples`](super::DiskTriples)
    /// over this store commits them at its first commit point.
    pub fn stats_rebuilt(&self) -> bool {
        self.stats_rebuilt
    }

    /// A **read-only** view over a pager another `DiskStore` (the writer) owns:
    /// counts are read from the header roots and the statistics mirror is
    /// loaded from the file as they are now; [`refresh`](Self::refresh)
    /// re-reads them after the writer committed more operations. Every write
    /// and commit through the view is refused.
    pub fn from_shared_pager(pager: Arc<RwLock<Pager>>) -> Result<DiskStore> {
        DiskStore::with_pager(pager, true)
    }

    /// The pager (and page cache) this store reads and writes through.
    pub fn shared_pager(&self) -> Arc<RwLock<Pager>> {
        Arc::clone(&self.pager)
    }

    /// A read-only view of this store's file (`path`) with a small page cache of
    /// its own, for a pass over a part of the file beside another thread's: on
    /// one pager the two would wait for each other's cache lock at every page.
    /// It has the counts of the header but no statistics: a pass needs none, and
    /// loading them takes a pass over all predicates.
    /// `None` if the file does not hold this store (it has pages that are not
    /// committed yet, or the path names another file) or cannot be opened once
    /// more; the pass can read this store then.
    pub(crate) fn second_reader(&self, path: &Path) -> Option<DiskStore> {
        // A pass reads each page once: the cache holds the way to it.
        const CACHE_PAGES: usize = 256;
        // Opening a missing file would create it.
        if self.read_pager().dirty_pages() > 0 || !path.is_file() {
            return None;
        }
        let pager = Arc::new(RwLock::new(Pager::open(path, CACHE_PAGES).ok()?));
        let mut reader = DiskStore::unread(Arc::clone(&pager), true);
        reader.read_counts(&Pager::lock_read(&pager)).ok()?;
        let counts = |ds: &DiskStore| {
            let terms = (ds.entity_count, ds.literal_count, ds.pred_count);
            (ds.triple_count, ds.quad_count, terms)
        };
        (counts(&reader) == counts(self)).then_some(reader)
    }

    /// Whether this is a read-only view (see
    /// [`from_shared_pager`](Self::from_shared_pager)).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn with_pager(pager: Arc<RwLock<Pager>>, read_only: bool) -> Result<DiskStore> {
        let mut store = DiskStore::unread(pager, read_only);
        store.refresh()?;
        Ok(store)
    }

    /// A store over `pager` that has not read its counts and statistics.
    fn unread(pager: Arc<RwLock<Pager>>, read_only: bool) -> DiskStore {
        DiskStore {
            pager,
            // The triple and quad indexes hold fixed-width keys and empty
            // values, so their nodes are classified in O(1) and binary-searched.
            spo: BTree::with_fixed_shape(SPO, 12, 0),
            pos: BTree::with_fixed_shape(POS, 12, 0),
            osp: BTree::with_fixed_shape(OSP, 12, 0),
            entity2id: BTree::new(ENTITY2ID),
            literal2id: BTree::new(LITERAL2ID),
            predicate2id: BTree::new(PREDICATE2ID),
            id2entity: IvArray::new(ID2ENTITY),
            id2literal: IvArray::new(ID2LITERAL),
            id2predicate: IvArray::new(ID2PREDICATE),
            sp2o_vlist: BTree::new(SP2O_VLIST),
            gspo: BTree::with_fixed_shape(GSPO, 16, 0),
            quad_count: 0,
            vstree_stale: false,
            pred_stats: IvArray::new(PRED_STATS),
            stats: Vec::new(),
            nonempty_preds: 0,
            stats_undo: Vec::new(),
            triple_count: 0,
            entity_count: 0,
            literal_count: 0,
            pred_count: 0,
            distinct_subj: 0,
            distinct_obj: 0,
            compacted: false,
            disk_dict: Mutex::new(None),
            read_only,
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            version: AtomicU64::new(0),
            stats_rebuilt: false,
            quad_refs: None,
        }
    }

    /// Re-read every counter from the header roots and reload the statistics
    /// mirror (`O(P)`). A writer's own counters are always current; this is for
    /// a read-only view catching up with its writer.
    pub fn refresh(&mut self) -> Result<()> {
        let shared = Arc::clone(&self.pager);
        let pager = Pager::lock_read(&shared);
        self.read_counts(&pager)?;
        let mut stats = vec![(0u32, 0u32, 0u32); self.pred_count as usize];
        self.pred_stats
            .for_each_range(&pager, 0, self.pred_count, |p, rec| {
                if let Some(st) = decode_pred_stat(rec) {
                    stats[p as usize] = st;
                }
                ControlFlow::Continue(())
            })?;
        self.nonempty_preds = stats.iter().filter(|s| s.0 > 0).count();
        self.stats = stats;
        self.stats_undo.clear();
        self.quad_refs = None;
        *self
            .disk_dict
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.version.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Read every counter from the header roots of `pager`, this store's.
    fn read_counts(&mut self, pager: &Pager) -> Result<()> {
        // The term counts are dense ids into the `id2*` arrays, so a count
        // past their capacity is a damaged header: fail here, before anything
        // is sized from it.
        let dense = |slot: usize, what: &str| -> Result<u32> {
            let n = pager.root(slot);
            if n > ivarray::CAPACITY as u64 {
                return Err(GStoreError::Database(format!(
                    "corrupt kvstore header: {what} count {n} exceeds the id capacity {}",
                    ivarray::CAPACITY
                )));
            }
            Ok(n as u32)
        };
        let (entity_count, literal_count, pred_count) = (
            dense(ROOT_ENTITY_COUNT, "entity")?,
            dense(ROOT_LITERAL_COUNT, "literal")?,
            dense(ROOT_PRED_COUNT, "predicate")?,
        );
        self.triple_count = pager.root(ROOT_TRIPLE_COUNT);
        self.entity_count = entity_count;
        self.literal_count = literal_count;
        self.pred_count = pred_count;
        self.compacted = pager.root(ROOT_COMPACTED) != 0;
        self.distinct_subj = pager.root(ROOT_DISTINCT_SUBJ) as u32;
        self.distinct_obj = pager.root(ROOT_DISTINCT_OBJ) as u32;
        self.quad_count = pager.root(ROOT_QUAD_COUNT);
        self.vstree_stale = pager.root(ROOT_VSTREE_STALE) != 0;
        Ok(())
    }

    /// Build a disk store from RDF files (directories and URLs expand, see
    /// [`import::sources_from_paths`]). The format of each file is detected by
    /// its extension exactly as for an in-memory build (N-Triples / Turtle /
    /// N-Quads / TriG / RDF-XML / JSON-LD / RDFa; unknown → Turtle). The input
    /// streams in; N-Quads / TriG statements keep their named graph (the GSPO
    /// quad index), matching `Database::build_from_files`. Strict.
    pub fn build_files<P1: AsRef<Path>, P2: AsRef<Path>>(
        path: P1,
        cache_pages: usize,
        rdf_files: &[P2],
    ) -> Result<DiskStore> {
        let mut store = DiskStore::open(path, cache_pages)?;
        let sources = import::sources_from_paths(rdf_files)?;
        store.import_sources(&sources, &import::ImportOptions::strict(), &mut ())?;
        store.flush()?;
        Ok(store)
    }

    /// Stream RDF `sources` into this store (see [`crate::parser::import`]):
    /// default-graph statements into the triple indexes, named-graph ones into
    /// the GSPO quad index. Returns the import counts.
    pub fn import_sources(
        &mut self,
        sources: &[import::Source],
        opts: &import::ImportOptions,
        log: &mut dyn import::ErrorLog,
    ) -> Result<import::ImportReport> {
        import::import_sources(sources, "build", opts, log, &mut |batch: &mut Vec<Quad>| {
            for q in batch.drain(..) {
                self.insert_quad(&q)?;
            }
            Ok(())
        })
    }

    /// Insert one imported quad (a default-graph triple when it has no graph;
    /// a graph label is an IRI). Returns `true` if newly added.
    fn insert_quad(&mut self, q: &Quad) -> Result<bool> {
        match &q.graph {
            None => self.insert_keys(
                &q.subject.dict_key(),
                &q.predicate.dict_key(),
                &q.object.dict_key(),
                q.object.is_literal(),
            ),
            Some(g) => self.insert_quad_keys(
                &g.dict_key(),
                &q.subject.dict_key(),
                &q.predicate.dict_key(),
                &q.object.dict_key(),
                q.object.is_literal(),
            ),
        }
    }

    /// Build a disk store from an in-memory RDF document (handy for tests).
    pub fn build_str<P: AsRef<Path>>(
        path: P,
        cache_pages: usize,
        content: &str,
    ) -> Result<DiskStore> {
        let mut store = DiskStore::open(path, cache_pages)?;
        let opts = import::ImportOptions {
            blank_nodes: import::BlankNodes::Keep,
            ..import::ImportOptions::strict()
        };
        import::import_reader(
            content.as_bytes(),
            import::RdfFormat::Turtle,
            "<string>",
            &opts,
            &mut (),
            &mut |batch: &mut Vec<Quad>| {
                for q in batch.drain(..) {
                    store.insert_quad(&q)?;
                }
                Ok(())
            },
        )?;
        store.flush()?;
        Ok(store)
    }

    // ---- write operations ---------------------------------------------------

    fn check_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(GStoreError::Database(
                "this kvstore view is read-only".into(),
            ));
        }
        Ok(())
    }

    /// The term counts (each space's high-water mark: freed holes included)
    /// as the header holds them now. A Stream-mode database interns and
    /// frees terms through a writable [`DiskDict`] on this store's pager (one
    /// operation each, which sets the count roots), and every intern of this
    /// store sets them too, so the header, not this struct, is authoritative:
    /// with a free list a count can also go down (the trim of the highest
    /// ids).
    fn header_term_counts(&self, pager: &Pager) -> (u32, u32, u32) {
        let root = |slot: usize| -> u32 { u32::try_from(pager.root(slot)).unwrap_or(u32::MAX) };
        (
            root(ROOT_ENTITY_COUNT),
            root(ROOT_LITERAL_COUNT),
            root(ROOT_PRED_COUNT),
        )
    }

    /// Whether this file keeps a free-id list (feature `FREE_IDS`): ids of
    /// deleted terms are freed and reused only then. New databases start with
    /// it; a pre-Phase-6 file gets it from [`enable_reclaim`](Self::enable_reclaim).
    pub fn frees_ids(&self) -> bool {
        disk_dict::frees_ids(&self.read_pager())
    }

    /// Turn on id reclamation for this file (`gcompact --enable-reclaim`):
    /// sets the `FREE_IDS` feature bit and `MAGIC_V2`, written by the next
    /// [`flush`](Self::flush). Binaries older than Phase 6 refuse the file
    /// from then on ("not a gStore KV file"). A no-op if it is on already.
    pub fn enable_reclaim(&mut self) -> Result<()> {
        self.check_writable()?;
        let mut pager = Pager::lock_write(&self.pager);
        disk_dict::enable_free_ids(&mut pager)
    }

    /// The free ids of each space `[entity, literal, predicate]` (all 0
    /// without the `FREE_IDS` feature).
    pub fn free_counts(&self) -> [u64; 3] {
        let pager = self.read_pager();
        Space::ALL.map(|s| disk_dict::space_roots(&pager, s).1)
    }

    /// Check the free-id list (a no-op without the `FREE_IDS` feature):
    /// every entry is below its space's high-water mark and names no term
    /// (its `id2*` slot is empty), none is the highest index (the trim keeps
    /// that allocated), and each space's `FREE_COUNT_*` equals its entries.
    /// `Err` names the first violation.
    pub fn verify_free_list(&self) -> Result<()> {
        let pager = self.read_pager();
        if !disk_dict::frees_ids(&pager) {
            return Ok(());
        }
        for space in Space::ALL {
            let (alloc, free) = disk_dict::space_roots(&pager, space);
            let tag = match space {
                Space::Entity => b'E',
                Space::Literal => b'L',
                Space::Predicate => b'P',
            };
            let arr = match space {
                Space::Entity => &self.id2entity,
                Space::Literal => &self.id2literal,
                Space::Predicate => &self.id2predicate,
            };
            let mut entries = Vec::new();
            disk_dict::free_tree().scan_prefix_with(&pager, &[tag], |k, _| {
                if k.len() == 5 {
                    entries.push(super::bptree::de32(&k[1..5]));
                }
                ControlFlow::Continue(())
            })?;
            if entries.len() as u64 != free {
                return Err(GStoreError::Database(format!(
                    "integrity: the {} free list holds {} ids, its count says {free}",
                    space.name(),
                    entries.len()
                )));
            }
            for index in entries {
                if u64::from(index) + 1 >= alloc {
                    return Err(GStoreError::Database(format!(
                        "integrity: free {} index {index} is not below the highest allocated \
                         index ({} ids allocated)",
                        space.name(),
                        alloc
                    )));
                }
                if arr.get(&pager, index)?.is_some() {
                    return Err(GStoreError::Database(format!(
                        "integrity: free {} index {index} still names a term",
                        space.name()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Each space's high-water mark `[entity, literal, predicate]`: one past
    /// the highest index allocated (holes included; a literal's index is its
    /// id minus `LITERAL_FIRST_ID`).
    pub fn term_limits(&self) -> [u64; 3] {
        let (e, l, p) = self.term_counts();
        [u64::from(e), u64::from(l), u64::from(p)]
    }

    /// Remove the term `key` of `space` and free its id, as one atomic
    /// operation — the Materialize-mode write-through of a reclaimed term.
    /// `Ok(false)`, writing nothing, without the `FREE_IDS` feature, for an
    /// unknown key, or when this store still references the term (the working
    /// set decided it is unused; the store keeps it rather than corrupt
    /// itself): a triple of the default graph, or a named-graph quad in any
    /// position — graph, subject, predicate or object (review disk#3: only a
    /// graph IRI was checked, so a term only a quad used was freed and the
    /// next new term took its id, changing the quad). The quad check reads
    /// the terms the quads use, gathered from `GSPO` once (`O(quads)`) and
    /// kept current by the quad writes after (`O(1)` each).
    pub fn free_key(&mut self, space: Space, key: &str) -> Result<bool> {
        if !self.frees_ids() {
            return Ok(false);
        }
        self.write_op(|st, pg| {
            let tree = match space {
                Space::Entity => &st.entity2id,
                Space::Literal => &st.literal2id,
                Space::Predicate => &st.predicate2id,
            };
            let Some(id) = lookup_id(tree, pg, key.as_bytes())? else {
                return Ok(false);
            };
            let referenced = match space {
                Space::Predicate => st.pos.prefix_exists(pg, &be32(id))?,
                _ => st.spo.prefix_exists(pg, &be32(id))? || st.osp.prefix_exists(pg, &be32(id))?,
            } || st.quads_reference(pg, space, id)?;
            if referenced {
                return Ok(false);
            }
            let arr = match space {
                Space::Entity => st.id2entity,
                Space::Literal => st.id2literal,
                Space::Predicate => st.id2predicate,
            };
            let tree = match space {
                Space::Entity => st.entity2id,
                Space::Literal => st.literal2id,
                Space::Predicate => st.predicate2id,
            };
            let freed = disk_dict::free_term_in(pg, space, id, &tree, &arr)?;
            st.sync_term_counts(pg);
            Ok(freed)
        })
    }

    /// Whether a named-graph quad uses the term `id` of `space` (see
    /// [`QuadRefs`]), gathering the quads' terms first if they are not.
    fn quads_reference(&mut self, pager: &Pager, space: Space, id: u32) -> Result<bool> {
        if self.quad_refs.is_none() {
            let mut refs = QuadRefs::default();
            scan_keys(&self.gspo, pager, &[], 16, |k| {
                let t = IdTriple::new(id_at(k, 4), id_at(k, 8), id_at(k, 12));
                refs.quad(id_at(k, 0), t, true);
            })?;
            self.quad_refs = Some(refs);
        }
        Ok(self
            .quad_refs
            .as_ref()
            .is_some_and(|r| r.references(space, id)))
    }

    /// Catch this struct's term counters up with the header (see
    /// [`header_term_counts`](Self::header_term_counts)).
    fn sync_term_counts(&mut self, pager: &Pager) {
        let (e, l, p) = self.header_term_counts(pager);
        self.entity_count = e;
        self.literal_count = l;
        self.pred_count = p;
    }

    /// The current term counts `(entities, literals, predicates)`, terms
    /// interned through a shared [`DiskDict`] included.
    fn term_counts(&self) -> (u32, u32, u32) {
        let pager = self.read_pager();
        self.header_term_counts(&pager)
    }

    /// One past the highest predicate id with a statistics record: every
    /// predicate with a triple is below it.
    pub fn predicate_stat_limit(&self) -> PredId {
        self.stats.len() as PredId
    }

    fn counters(&self) -> Counters {
        Counters {
            triple_count: self.triple_count,
            entity_count: self.entity_count,
            literal_count: self.literal_count,
            pred_count: self.pred_count,
            distinct_subj: self.distinct_subj,
            distinct_obj: self.distinct_obj,
            quad_count: self.quad_count,
            vstree_stale: self.vstree_stale,
            compacted: self.compacted,
            nonempty_preds: self.nonempty_preds,
            stats_len: self.stats.len(),
        }
    }

    fn restore_counters(&mut self, c: Counters) {
        for (p, before) in std::mem::take(&mut self.stats_undo).into_iter().rev() {
            if let Some(slot) = self.stats.get_mut(p as usize) {
                *slot = before;
            }
        }
        self.stats.truncate(c.stats_len);
        self.triple_count = c.triple_count;
        self.entity_count = c.entity_count;
        self.literal_count = c.literal_count;
        self.pred_count = c.pred_count;
        self.distinct_subj = c.distinct_subj;
        self.distinct_obj = c.distinct_obj;
        self.quad_count = c.quad_count;
        self.vstree_stale = c.vstree_stale;
        self.compacted = c.compacted;
        self.nonempty_preds = c.nonempty_preds;
    }

    /// Run one logical write as a single pager operation under the pager write
    /// lock (see the module docs): it commits as a whole or, on error, leaves
    /// no trace in the pages, the header or this struct's counters. A panic
    /// inside the operation (a bug) is rolled back and returned as an error
    /// the same way, instead of unwinding through the write guard: that would
    /// poison the pager for every reader and writer sharing it.
    fn write_op<R>(
        &mut self,
        f: impl FnOnce(&mut DiskStore, &mut Pager) -> Result<R>,
    ) -> Result<R> {
        self.check_writable()?;
        // Cached SPO leaves of earlier versions are not used again.
        self.version.fetch_add(1, Ordering::AcqRel);
        let pager = Arc::clone(&self.pager);
        let mut guard = Pager::lock_write(&pager);
        // Terms a shared dictionary interned since the last operation.
        self.sync_term_counts(&guard);
        let before = self.counters();
        self.stats_undo.clear();
        let mut op = PagerOp::begin(&mut guard);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self, &mut op)))
            .unwrap_or_else(|panic| {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|m| m.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                Err(GStoreError::Database(format!(
                    "a disk write panicked and was rolled back: {what}"
                )))
            });
        match outcome {
            Ok(r) => {
                self.stats_undo.clear();
                if let Err(e) = op.commit() {
                    // Ending the operation failed (a nested abort rolled it
                    // back, or its commit failed): the quads' terms are
                    // gathered again from the pages on demand.
                    self.quad_refs = None;
                    return Err(e);
                }
                Ok(r)
            }
            Err(e) => {
                drop(op); // rolls the pages and the header back
                self.restore_counters(before);
                // The quad writes of the failed operation may have counted
                // terms: gathered again on demand.
                self.quad_refs = None;
                Err(e)
            }
        }
    }

    /// Intern `key` in `space` inside the caller's operation: an existing
    /// key answers its id; a new one takes the lowest free id (with the
    /// `FREE_IDS` feature) or the next one — bounded like the in-memory
    /// dictionary, so an entity id never spills into the literal range — and
    /// is written to `*2id` and `id2*` (keyed by the id relative to the
    /// space's first id, so the literal array stays compact from 0).
    fn intern_in(&mut self, pager: &mut Pager, space: Space, key: &str) -> Result<u32> {
        let (tree, arr) = match space {
            Space::Entity => (self.entity2id, self.id2entity),
            Space::Literal => (self.literal2id, self.id2literal),
            Space::Predicate => (self.predicate2id, self.id2predicate),
        };
        if let Some(id) = lookup_id(&tree, pager, key.as_bytes())? {
            return Ok(id);
        }
        // The counters of this struct catch up with the header first (a
        // shared dictionary may have interned or freed since), so the
        // allocation below starts from the header's state.
        self.sync_term_counts(pager);
        let id = disk_dict::allocate_id(pager, space)?;
        tree.insert(pager, key.as_bytes(), &be32(id))?;
        arr.insert(pager, id - space.first_id(), key.as_bytes())?;
        self.sync_term_counts(pager);
        Ok(id)
    }

    fn intern_entity_in(&mut self, pager: &mut Pager, key: &str) -> Result<EntityLiteralId> {
        self.intern_in(pager, Space::Entity, key)
    }

    fn intern_literal_in(&mut self, pager: &mut Pager, key: &str) -> Result<EntityLiteralId> {
        self.intern_in(pager, Space::Literal, key)
    }

    fn intern_predicate_in(&mut self, pager: &mut Pager, key: &str) -> Result<PredId> {
        self.intern_in(pager, Space::Predicate, key)
    }

    /// Intern an object key in the literal or the entity space.
    fn intern_object_in(
        &mut self,
        pager: &mut Pager,
        key: &str,
        is_literal: bool,
    ) -> Result<EntityLiteralId> {
        if is_literal {
            self.intern_literal_in(pager, key)
        } else {
            self.intern_entity_in(pager, key)
        }
    }

    /// Intern an entity key (one atomic operation); returns its id.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn intern_entity(&mut self, key: &str) -> Result<EntityLiteralId> {
        self.write_op(|st, pg| st.intern_entity_in(pg, key))
    }

    /// Intern a literal key (one atomic operation); returns its public id.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn intern_literal(&mut self, key: &str) -> Result<EntityLiteralId> {
        self.write_op(|st, pg| st.intern_literal_in(pg, key))
    }

    /// Intern a predicate key (one atomic operation); returns its id.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn intern_predicate(&mut self, key: &str) -> Result<PredId> {
        self.write_op(|st, pg| st.intern_predicate_in(pg, key))
    }

    /// Intern an object key in the literal or the entity space.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn intern_object(&mut self, key: &str, is_literal: bool) -> Result<EntityLiteralId> {
        self.write_op(|st, pg| st.intern_object_in(pg, key, is_literal))
    }

    /// Insert one triple; returns `true` if newly added.
    pub fn insert_triple(&mut self, t: &Triple) -> Result<bool> {
        self.insert_keys(
            &t.subject.dict_key(),
            &t.predicate.dict_key(),
            &t.object.dict_key(),
            t.object.is_literal(),
        )
    }

    /// Insert one default-graph triple given its dictionary keys (the
    /// [`Term::dict_key`] surface forms); `o_is_literal` selects the object's id
    /// space. New terms are interned in this store's own dictionary. Returns
    /// `true` if the triple was newly added. This is the write-through entry
    /// point the `Database` facade uses: it works on strings, so the in-memory
    /// working set's ids need not line up with this store's ids. The terms and
    /// the triple are one atomic operation.
    pub fn insert_keys(&mut self, s: &str, p: &str, o: &str, o_is_literal: bool) -> Result<bool> {
        self.write_op(|st, pg| {
            let s = st.intern_entity_in(pg, s)?;
            let p = st.intern_predicate_in(pg, p)?;
            let o = st.intern_object_in(pg, o, o_is_literal)?;
            st.insert_ids_in(pg, IdTriple::new(s, p, o))
        })
    }

    /// Delete one default-graph triple given its dictionary keys (see
    /// [`insert_keys`](Self::insert_keys)). Returns `false` if any term is
    /// unknown or the triple is absent. Dictionary entries are kept.
    pub fn delete_keys(&mut self, s: &str, p: &str, o: &str, o_is_literal: bool) -> Result<bool> {
        self.write_op(
            |st, pg| match st.lookup_keys_in(pg, s, p, o, o_is_literal)? {
                Some(t) => st.delete_ids_in(pg, t),
                None => Ok(false),
            },
        )
    }

    /// Resolve a triple's keys to ids without interning (`None` if any term is
    /// unknown to this store's dictionary).
    fn lookup_keys_in(
        &self,
        pager: &Pager,
        s: &str,
        p: &str,
        o: &str,
        o_is_literal: bool,
    ) -> Result<Option<IdTriple>> {
        let Some(s) = lookup_id(&self.entity2id, pager, s.as_bytes())? else {
            return Ok(None);
        };
        let Some(p) = lookup_id(&self.predicate2id, pager, p.as_bytes())? else {
            return Ok(None);
        };
        let otree = if o_is_literal {
            &self.literal2id
        } else {
            &self.entity2id
        };
        let Some(o) = lookup_id(otree, pager, o.as_bytes())? else {
            return Ok(None);
        };
        Ok(Some(IdTriple::new(s, p, o)))
    }

    // ---- named graphs (GSPO quad index) -----------------------------------

    /// Insert a triple into the named graph `g` (the graph IRI's dictionary key,
    /// e.g. `<http://ex/g>`). Returns `true` if the quad was newly added. The
    /// terms and the quad are one atomic operation.
    pub fn insert_quad_keys(
        &mut self,
        g: &str,
        s: &str,
        p: &str,
        o: &str,
        o_is_literal: bool,
    ) -> Result<bool> {
        self.write_op(|st, pg| {
            let g = st.intern_entity_in(pg, g)?;
            let s = st.intern_entity_in(pg, s)?;
            let p = st.intern_predicate_in(pg, p)?;
            let o = st.intern_object_in(pg, o, o_is_literal)?;
            st.insert_quad_ids_in(pg, g, IdTriple::new(s, p, o))
        })
    }

    /// Delete a triple from the named graph `g` (see
    /// [`insert_quad_keys`](Self::insert_quad_keys)). Returns `false` if any
    /// term is unknown or the quad is absent.
    pub fn delete_quad_keys(
        &mut self,
        g: &str,
        s: &str,
        p: &str,
        o: &str,
        o_is_literal: bool,
    ) -> Result<bool> {
        self.write_op(|st, pg| {
            let Some(t) = st.lookup_keys_in(pg, s, p, o, o_is_literal)? else {
                return Ok(false);
            };
            let Some(gid) = lookup_id(&st.entity2id, pg, g.as_bytes())? else {
                return Ok(false);
            };
            st.delete_quad_ids_in(pg, gid, t)
        })
    }

    fn insert_quad_ids_in(
        &mut self,
        pager: &mut Pager,
        g: EntityLiteralId,
        t: IdTriple,
    ) -> Result<bool> {
        let key = key4(g, t.sub, t.pred, t.obj);
        if self.gspo.contains(pager, &key)? {
            return Ok(false);
        }
        self.gspo.insert(pager, &key, b"")?;
        self.quad_count += 1;
        pager.set_root(ROOT_QUAD_COUNT, self.quad_count);
        if let Some(refs) = &mut self.quad_refs {
            refs.quad(g, t, true);
        }
        Ok(true)
    }

    fn delete_quad_ids_in(
        &mut self,
        pager: &mut Pager,
        g: EntityLiteralId,
        t: IdTriple,
    ) -> Result<bool> {
        if !self.gspo.delete(pager, &key4(g, t.sub, t.pred, t.obj))? {
            return Ok(false);
        }
        self.quad_count = self.quad_count.saturating_sub(1);
        pager.set_root(ROOT_QUAD_COUNT, self.quad_count);
        if let Some(refs) = &mut self.quad_refs {
            refs.quad(g, t, false);
        }
        Ok(true)
    }

    /// Insert the quad `(g, t)` by id (one atomic operation). The ids must be
    /// interned in this store. Returns `true` if newly added.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn insert_quad_ids(&mut self, g: EntityLiteralId, t: IdTriple) -> Result<bool> {
        self.write_op(|st, pg| st.insert_quad_ids_in(pg, g, t))
    }

    /// Delete the quad `(g, t)` by id (one atomic operation). Returns `true` if
    /// it existed.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn delete_quad_ids(&mut self, g: EntityLiteralId, t: IdTriple) -> Result<bool> {
        self.write_op(|st, pg| st.delete_quad_ids_in(pg, g, t))
    }

    /// Every named-graph quad as `(graph_id, triple)` in this store's id space,
    /// sorted by graph then `(s, p, o)`.
    pub fn quads(&self) -> Result<Vec<(EntityLiteralId, IdTriple)>> {
        let pager = self.read_pager();
        let mut out = with_hint(self.quad_count);
        scan_keys(&self.gspo, &pager, &[], 16, |k| {
            out.push((
                id_at(k, 0),
                IdTriple::new(id_at(k, 4), id_at(k, 8), id_at(k, 12)),
            ));
        })?;
        Ok(out)
    }

    /// Number of named-graph quads stored.
    pub fn quad_count(&self) -> u64 {
        self.quad_count
    }

    /// The named graphs as in-memory stores keyed by graph-IRI entity id (ids in
    /// this store's id space, so they line up with [`to_memory`](Self::to_memory)).
    pub fn named_to_memory(&self) -> Result<BTreeMap<u32, TripleStore>> {
        let mut grouped: BTreeMap<u32, Vec<IdTriple>> = BTreeMap::new();
        for (g, t) in self.quads()? {
            grouped.entry(g).or_default().push(t);
        }
        Ok(grouped
            .into_iter()
            .map(|(g, ts)| {
                let mut st = TripleStore::new();
                MutableStore::bulk_load(&mut st, ts);
                (g, st)
            })
            .collect())
    }

    // ---- VS-tree staleness -------------------------------------------------

    /// Whether a default-graph insert/delete happened since the last
    /// [`mark_vstree_fresh`](Self::mark_vstree_fresh): a VS-tree file built over
    /// this store's default graph must then be rebuilt before it is trusted as a
    /// candidate filter. The flag lives in the header, so it reaches disk in the
    /// same WAL-protected commit as the mutation that set it.
    pub fn vstree_stale(&self) -> bool {
        self.vstree_stale
    }

    /// Record that the VS-tree file beside this store was rebuilt from the
    /// current default graph (persisted on the next [`flush`](Self::flush)).
    pub fn mark_vstree_fresh(&mut self) {
        if self.read_only {
            return;
        }
        self.vstree_stale = false;
        Pager::lock_write(&self.pager).set_root(ROOT_VSTREE_STALE, 0);
    }

    /// Insert one triple by id: the three indexes, the counters and the
    /// statistics, inside the caller's operation.
    fn insert_ids_in(&mut self, pager: &mut Pager, t: IdTriple) -> Result<bool> {
        let spo = key3(t.sub, t.pred, t.obj);
        if self.spo.contains(pager, &spo)? {
            return Ok(false);
        }
        // Detect statistics transitions *before* inserting, while the trees still
        // reflect the pre-insert state: whether `sub` is a brand-new subject, `obj`
        // a brand-new object, and whether this is the first triple for `(sub,pred)`
        // / `(pred,obj)` (which move the per-predicate distinct-subject/object
        // counts). Each is a single O(height) prefix probe, not a scan.
        let sub_is_new = !self.spo.prefix_exists(pager, &be32(t.sub))?;
        let obj_is_new = !self.osp.prefix_exists(pager, &be32(t.obj))?;
        let sp_is_new = !self.spo.prefix_exists(pager, &cat(t.sub, t.pred))?;
        let po_is_new = !self.pos.prefix_exists(pager, &cat(t.pred, t.obj))?;

        // Flag a beside-the-store VS-tree as stale with this mutation (both land
        // in the same commit: the operation is never split).
        self.vstree_stale = true;
        pager.set_root(ROOT_VSTREE_STALE, 1);
        self.spo.insert(pager, &spo, b"")?;
        self.pos.insert(pager, &key3(t.pred, t.obj, t.sub), b"")?;
        self.osp.insert(pager, &key3(t.obj, t.sub, t.pred), b"")?;
        self.triple_count += 1;
        pager.set_root(ROOT_TRIPLE_COUNT, self.triple_count);

        // Fold the transitions into the maintained statistics.
        if sub_is_new {
            self.distinct_subj += 1;
            pager.set_root(ROOT_DISTINCT_SUBJ, self.distinct_subj as u64);
        }
        if obj_is_new {
            self.distinct_obj += 1;
            pager.set_root(ROOT_DISTINCT_OBJ, self.distinct_obj as u64);
        }
        let (num, dsub, dobj) = self.stat(t.pred);
        self.set_pred_stat(
            pager,
            t.pred,
            (
                count_up(num),
                dsub.saturating_add(sp_is_new as u32),
                dobj.saturating_add(po_is_new as u32),
            ),
        )?;

        if self.compacted {
            // The VList index no longer reflects the data; reads must rescan.
            self.compacted = false;
            pager.set_root(ROOT_COMPACTED, 0);
        }
        Ok(true)
    }

    /// Delete one triple by id from all three indexes, inside the caller's
    /// operation.
    fn delete_ids_in(&mut self, pager: &mut Pager, t: IdTriple) -> Result<bool> {
        let spo = key3(t.sub, t.pred, t.obj);
        if !self.spo.contains(pager, &spo)? {
            return Ok(false);
        }
        self.vstree_stale = true;
        pager.set_root(ROOT_VSTREE_STALE, 1);
        self.spo.delete(pager, &spo)?;
        self.pos.delete(pager, &key3(t.pred, t.obj, t.sub))?;
        self.osp.delete(pager, &key3(t.obj, t.sub, t.pred))?;
        self.triple_count -= 1;
        pager.set_root(ROOT_TRIPLE_COUNT, self.triple_count);

        // Mirror the insert transitions: probe *after* deletion to see whether the
        // last triple carrying each aggregate is gone, and step the maintained
        // statistics down accordingly.
        let sub_gone = !self.spo.prefix_exists(pager, &be32(t.sub))?;
        let obj_gone = !self.osp.prefix_exists(pager, &be32(t.obj))?;
        let sp_gone = !self.spo.prefix_exists(pager, &cat(t.sub, t.pred))?;
        let po_gone = !self.pos.prefix_exists(pager, &cat(t.pred, t.obj))?;
        if sub_gone {
            self.distinct_subj = self.distinct_subj.saturating_sub(1);
            pager.set_root(ROOT_DISTINCT_SUBJ, self.distinct_subj as u64);
        }
        if obj_gone {
            self.distinct_obj = self.distinct_obj.saturating_sub(1);
            pager.set_root(ROOT_DISTINCT_OBJ, self.distinct_obj as u64);
        }
        let (num, dsub, dobj) = self.stat(t.pred);
        self.set_pred_stat(
            pager,
            t.pred,
            (
                count_down(num),
                dsub.saturating_sub(sp_gone as u32),
                dobj.saturating_sub(po_gone as u32),
            ),
        )?;

        if self.compacted {
            self.compacted = false;
            pager.set_root(ROOT_COMPACTED, 0);
        }
        Ok(true)
    }

    /// Insert one default-graph triple by id (one atomic operation). The ids
    /// must be interned in this store. Returns `true` if newly added.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn insert_ids(&mut self, t: IdTriple) -> Result<bool> {
        self.write_op(|st, pg| st.insert_ids_in(pg, t))
    }

    /// Delete one triple from all three indexes (gStore `KVstore::removeTriple`),
    /// by id, as one atomic operation. Returns `true` if it existed. Dictionary
    /// entries are intentionally kept (gStore does not reclaim string ids on
    /// triple deletion); only the triple indexes shrink, with the B+ trees
    /// merging underfull nodes and freeing pages.
    #[allow(dead_code)] // crate API for the Phase 6 writers (DiskTriples, bulk build)
    pub(crate) fn delete_ids(&mut self, t: IdTriple) -> Result<bool> {
        self.write_op(|st, pg| st.delete_ids_in(pg, t))
    }

    /// Delete one triple given its terms (see `delete_ids`).
    /// Returns `false` (no change) if any term is unknown or the triple is
    /// absent.
    pub fn delete_triple(&mut self, t: &Triple) -> Result<bool> {
        self.delete_keys(
            &t.subject.dict_key(),
            &t.predicate.dict_key(),
            &t.object.dict_key(),
            t.object.is_literal(),
        )
    }

    /// The mirrored statistics record of `pred` (`(0,0,0)` if it has none).
    fn stat(&self, pred: PredId) -> PredStat {
        self.stats.get(pred as usize).copied().unwrap_or((0, 0, 0))
    }

    /// Write `pred`'s statistics record to the file and the mirror.
    fn set_pred_stat(&mut self, pager: &mut Pager, pred: PredId, st: PredStat) -> Result<()> {
        write_pred_stat(&self.pred_stats, pager, pred, st)?;
        let i = pred as usize;
        if self.stats.len() <= i {
            self.stats.resize(i + 1, (0, 0, 0));
        }
        let before = std::mem::replace(&mut self.stats[i], st);
        self.stats_undo.push((pred, before));
        match (before.0 > 0, st.0 > 0) {
            (false, true) => self.nonempty_preds += 1,
            (true, false) => self.nonempty_preds -= 1,
            _ => {}
        }
        Ok(())
    }

    /// Commit every completed operation durably (one WAL-protected pager
    /// flush). Through `&self`: every operation keeps the header roots
    /// current, so there is nothing else to write. Refused on a read-only view.
    ///
    /// The log is written, applied and fsynced under the pager's *shared*
    /// guard ([`Pager::commit_shared`]): readers of the shared pager (the
    /// out-of-core dictionary, read-only views) go on meanwhile; only taking
    /// the batch and marking it clean hold the exclusive guard (review
    /// disk#10).
    pub fn commit(&self) -> Result<()> {
        self.check_writable()?;
        let staged = self.read_pager().commit_shared()?;
        Pager::lock_write(&self.pager).finish_commit(staged)
    }

    /// The pager's [`wal_batches`](Pager::wal_batches): flushes of this
    /// file that got as far as naming their write-ahead log.
    pub fn wal_batches(&self) -> u64 {
        self.read_pager().wal_batches()
    }

    /// The pager's [`durable_wal_batches`](Pager::durable_wal_batches):
    /// flushes of this file whose write-ahead log's name was made durable.
    pub fn durable_wal_batches(&self) -> u64 {
        self.read_pager().durable_wal_batches()
    }

    /// Persist counters and flush all dirty pages (see [`commit`](Self::commit)).
    pub fn flush(&mut self) -> Result<()> {
        self.check_writable()?;
        let shared = Arc::clone(&self.pager);
        let mut guard = Pager::lock_write(&shared);
        let pager = &mut *guard;
        // The term counts are the header's (every intern and free sets them).
        self.sync_term_counts(pager);
        pager.set_root(ROOT_TRIPLE_COUNT, self.triple_count);
        pager.set_root(ROOT_DISTINCT_SUBJ, self.distinct_subj as u64);
        pager.set_root(ROOT_DISTINCT_OBJ, self.distinct_obj as u64);
        pager.set_root(ROOT_QUAD_COUNT, self.quad_count);
        pager.set_root(ROOT_VSTREE_STALE, self.vstree_stale as u64);
        pager.flush()
    }

    // ---- counts -----------------------------------------------------------

    pub fn triple_count(&self) -> u64 {
        self.triple_count
    }
    /// Live entities: the ids allocated minus the free ones (terms a shared
    /// [`DiskDict`] interned or freed included).
    pub fn entity_num(&self) -> usize {
        self.live_terms(Space::Entity)
    }
    /// Live literals (see [`entity_num`](Self::entity_num)).
    pub fn literal_num(&self) -> usize {
        self.live_terms(Space::Literal)
    }
    /// Live predicates (see [`entity_num`](Self::entity_num)).
    pub fn predicate_num(&self) -> usize {
        self.live_terms(Space::Predicate)
    }

    fn live_terms(&self, space: Space) -> usize {
        let (alloc, free) = disk_dict::space_roots(&self.read_pager(), space);
        alloc.saturating_sub(free) as usize
    }

    // ---- degree / cardinality statistics (gStore KVstore degree APIs) -----
    //
    // These mirror gStore's degree/statistics surface. The per-predicate and
    // global distinct counts are read from maintained counters in O(1); the
    // per-key degree lookups are degree-bounded prefix counts over the triple
    // B+trees (the analogue of reading a gStore value-list length), never a
    // whole-table scan.

    /// Out-degree of `sub`: number of triples with `sub` as subject (gStore
    /// `getEntityOutDegree`). Degree-bounded prefix count over SPO.
    pub fn subject_degree(&self, sub: EntityLiteralId) -> Result<usize> {
        let pager = self.read_pager();
        self.spo.count_prefix(&pager, &be32(sub))
    }

    /// In-degree of `obj`: number of triples with `obj` as object (gStore
    /// `getEntityInDegree`). Degree-bounded prefix count over OSP.
    pub fn object_degree(&self, obj: EntityLiteralId) -> Result<usize> {
        let pager = self.read_pager();
        self.osp.count_prefix(&pager, &be32(obj))
    }

    /// Number of objects for `(sub, pred)` — gStore `getSubjectPredicateDegree`.
    /// Degree-bounded prefix count over SPO (independent of VList compaction,
    /// since SPO is always authoritative).
    pub fn subject_predicate_degree(&self, sub: EntityLiteralId, pred: PredId) -> Result<usize> {
        let pager = self.read_pager();
        self.spo.count_prefix(&pager, &cat(sub, pred))
    }

    /// Number of subjects for `(obj, pred)` — gStore `getObjectPredicateDegree`.
    /// Degree-bounded prefix count over POS.
    pub fn object_predicate_degree(&self, obj: EntityLiteralId, pred: PredId) -> Result<usize> {
        let pager = self.read_pager();
        self.pos.count_prefix(&pager, &cat(pred, obj))
    }

    /// Triples with predicate `pred` (gStore `pre2num`) — maintained, O(1).
    pub fn pred_num(&self, pred: PredId) -> usize {
        self.stat(pred).0 as usize
    }

    /// Distinct subjects with predicate `pred` (gStore `pre2sub`) — maintained.
    pub fn pred_subject_count(&self, pred: PredId) -> usize {
        self.stat(pred).1 as usize
    }

    /// Distinct objects with predicate `pred` (gStore `pre2obj`) — maintained.
    pub fn pred_object_count(&self, pred: PredId) -> usize {
        self.stat(pred).2 as usize
    }

    /// Distinct ids appearing as a subject (exact, maintained).
    pub fn distinct_subject_count(&self) -> usize {
        self.distinct_subj as usize
    }

    /// Distinct ids appearing as an object (exact, maintained).
    pub fn distinct_object_count(&self) -> usize {
        self.distinct_obj as usize
    }

    /// Predicates with at least one triple (exact, maintained).
    pub fn nonempty_predicate_count(&self) -> usize {
        self.nonempty_preds
    }

    /// Recompute every maintained statistic (per-predicate `pre2num`/`pre2sub`/
    /// `pre2obj` and the distinct subject/object counts) from the authoritative
    /// SPO index. Called automatically by [`open`](Self::open) for a database
    /// written before the statistics existed; also usable as an explicit repair
    /// after an out-of-band bulk load. Idempotent (recomputing yields the values
    /// the incremental path already maintains).
    pub fn rebuild_stats(&mut self) -> Result<()> {
        // 1. Aggregate from the authoritative triples (one SPO scan).
        let all = self.try_iter_spo().map_err(GStoreError::Io)?;
        let np = self.term_counts().2 as usize;
        let mut num = vec![0u32; np];
        let mut psub: Vec<HashSet<u32>> = vec![HashSet::new(); np];
        let mut pobj: Vec<HashSet<u32>> = vec![HashSet::new(); np];
        let mut subs: HashSet<u32> = HashSet::new();
        let mut objs: HashSet<u32> = HashSet::new();
        for t in &all {
            subs.insert(t.sub);
            objs.insert(t.obj);
            if let Some(p) = num.get_mut(t.pred as usize) {
                *p = count_up(*p);
                psub[t.pred as usize].insert(t.sub);
                pobj[t.pred as usize].insert(t.obj);
            }
        }

        // 2. Write the recomputed statistics as one operation.
        self.write_op(|st, pager| {
            for p in 0..np as u32 {
                let i = p as usize;
                st.set_pred_stat(
                    pager,
                    p,
                    (num[i], psub[i].len() as u32, pobj[i].len() as u32),
                )?;
            }
            st.distinct_subj = subs.len() as u32;
            st.distinct_obj = objs.len() as u32;
            pager.set_root(ROOT_DISTINCT_SUBJ, st.distinct_subj as u64);
            pager.set_root(ROOT_DISTINCT_OBJ, st.distinct_obj as u64);
            Ok(())
        })
    }

    // ---- dictionary resolution -------------------------------------------

    pub fn term_id(&self, t: &Term) -> Result<Option<EntityLiteralId>> {
        let key = t.dict_key();
        let pager = self.read_pager();
        let tree = if t.is_literal() {
            &self.literal2id
        } else {
            &self.entity2id
        };
        lookup_id(tree, &pager, key.as_bytes())
    }

    pub fn predicate_id(&self, dict_key: &str) -> Result<Option<PredId>> {
        let pager = self.read_pager();
        lookup_id(&self.predicate2id, &pager, dict_key.as_bytes())
    }

    pub fn id_to_string(&self, id: EntityLiteralId) -> Result<Option<String>> {
        let pager = self.read_pager();
        // Literals are keyed by their local index (see `intern_literal`).
        let (arr, key) = if is_literal_id(id) {
            (&self.id2literal, id - LITERAL_FIRST_ID)
        } else {
            (&self.id2entity, id)
        };
        arr.get_with(&pager, key, |b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn predicate_to_string(&self, id: PredId) -> Result<Option<String>> {
        let pager = self.read_pager();
        self.id2predicate
            .get_with(&pager, id, |b| String::from_utf8_lossy(b).into_owned())
    }

    // ---- fallible reads in the C1 contract order -------------------------

    /// The pager for reading. Poison-tolerant (review conc#8): a panic
    /// under the write guard leaves the pages consistent and the pager
    /// failed, so reads go on and writes are refused ([`Pager::lock_read`]).
    fn read_pager(&self) -> RwLockReadGuard<'_, Pager> {
        Pager::lock_read(&self.pager)
    }

    /// The POS tree with the pager to read it.
    pub(super) fn pos_index(&self) -> (BTree, RwLockReadGuard<'_, Pager>) {
        (self.pos, self.read_pager())
    }

    /// The SPO keys in `[lo, hi]`, read through this thread's [`SpoWalk`]
    /// (see there). Equal to a prefix scan of the tree over the same range.
    fn spo_range(&self, pager: &Pager, lo: SpoKey, hi: SpoKey) -> io::Result<Vec<SpoKey>> {
        let version = self.version.load(Ordering::Acquire);
        let pager_gen = pager.write_generation();
        let mut out = Vec::new();
        let walked = SPO_WALK.try_with(|cell| -> Option<io::Result<()>> {
            let mut walk = cell.try_borrow_mut().ok()?;
            if walk.instance != self.instance
                || walk.version != version
                || walk.pager_gen != pager_gen
            {
                *walk = SpoWalk {
                    instance: self.instance,
                    version,
                    pager_gen,
                    // Optimistic: the first reads try stepping.
                    score: SPO_WALK_SCORE_ON,
                    ..SpoWalk::default()
                };
            }
            let try_step = if walk.score >= SPO_WALK_SCORE_ON {
                walk.reads = 0;
                true
            } else {
                walk.reads = walk.reads.wrapping_add(1);
                walk.reads % SPO_WALK_RETRY == 0
            };
            let stepped = walk.collect(&self.spo, pager, lo, hi, try_step, &mut out);
            Some(io(stepped.map(|stepped| {
                // Only a read that tried stepping tells about locality.
                if try_step {
                    walk.score = if stepped {
                        (walk.score + SPO_WALK_HIT).min(SPO_WALK_SCORE_MAX)
                    } else {
                        walk.score.saturating_sub(SPO_WALK_MISS)
                    };
                }
            })))
        });
        match walked {
            Ok(Some(done)) => {
                if done.is_err() {
                    // A failed read leaves no cursor behind.
                    let _ = SPO_WALK.try_with(|cell| {
                        if let Ok(mut walk) = cell.try_borrow_mut() {
                            *walk = SpoWalk::default();
                        }
                    });
                }
                done.map(|()| out)
            }
            // No thread-local storage (thread teardown) or re-entered: scan.
            _ => {
                let mut out = Vec::new();
                let mut cursor = io(self.spo.cursor_ge(pager, &key3(lo.0, lo.1, lo.2)))?;
                while let Some(k) = io(next_spo(&mut cursor, pager))? {
                    if k > hi {
                        break;
                    }
                    out.push(k);
                }
                Ok(out)
            }
        }
    }

    /// `s p o` — does this exact triple exist?
    pub fn try_exists(
        &self,
        s: EntityLiteralId,
        p: PredId,
        o: EntityLiteralId,
    ) -> io::Result<bool> {
        let k = (s, p, o);
        Ok(!self.spo_range(&self.read_pager(), k, k)?.is_empty())
    }

    /// `s ? ?` → `(pred, obj)` pairs, sorted.
    pub fn try_po_by_s(&self, s: EntityLiteralId) -> io::Result<Vec<(PredId, EntityLiteralId)>> {
        let (lo, hi) = ((s, 0, 0), (s, u32::MAX, u32::MAX));
        let keys = self.spo_range(&self.read_pager(), lo, hi)?;
        Ok(keys.into_iter().map(|(_, p, o)| (p, o)).collect())
    }

    /// `s p ?` → objects, ascending. When the store has been
    /// [`compact`](Self::compact)ed, this is a point lookup into the VList index
    /// and a varint decode (following an [`overflow`] page chain for an oversize
    /// group), instead of a multi-key prefix scan; it transparently falls back
    /// to the SPO scan for any group not present in the index.
    pub fn try_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> io::Result<Vec<EntityLiteralId>> {
        let pager = self.read_pager();
        // The flag in the shared header, not this struct's copy: a read-only
        // view must see the writer's invalidation at once, as its other reads
        // see the writer's pages.
        if pager.root(ROOT_COMPACTED) != 0 {
            if let Some(rec) = io(self.sp2o_vlist.get(&pager, &cat(s, p)))? {
                let bytes = io(materialize_vlist(&pager, &rec))?;
                // review robust#11: a record that does not decode is
                // corruption, reported like any other read error (contract
                // C2), not an empty list.
                return vlist::decode_u32s(&bytes).ok_or_else(|| {
                    to_io(malformed(&format!(
                        "the VList of subject {s} and predicate {p} does not decode"
                    )))
                });
            }
        }
        let (lo, hi) = ((s, p, 0), (s, p, u32::MAX));
        let keys = self.spo_range(&pager, lo, hi)?;
        Ok(keys.into_iter().map(|(_, _, o)| o).collect())
    }

    /// `s ? o` → predicates linking subject to object, ascending.
    pub fn try_p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> io::Result<Vec<PredId>> {
        // OSP key = (o, s, p); prefix (o, s) → p.
        let mut out = Vec::new();
        io(scan_keys(
            &self.osp,
            &self.read_pager(),
            &cat(o, s),
            12,
            |k| {
                out.push(id_at(k, 8));
            },
        ))?;
        Ok(out)
    }

    /// `? ? o` → `(pred, sub)` pairs, sorted.
    pub fn try_ps_by_o(&self, o: EntityLiteralId) -> io::Result<Vec<(PredId, EntityLiteralId)>> {
        // OSP key = (o, s, p): the scan yields (s, p) order; sort to (p, s).
        let mut keys = Vec::new();
        io(scan_keys(
            &self.osp,
            &self.read_pager(),
            &be32(o),
            12,
            |k| {
                keys.push(pack(id_at(k, 8), id_at(k, 4)));
            },
        ))?;
        Ok(sorted_pairs(keys))
    }

    /// `? p o` → subjects, ascending.
    pub fn try_s_by_po(&self, p: PredId, o: EntityLiteralId) -> io::Result<Vec<EntityLiteralId>> {
        let mut out = Vec::new();
        io(scan_keys(
            &self.pos,
            &self.read_pager(),
            &cat(p, o),
            12,
            |k| {
                out.push(id_at(k, 8));
            },
        ))?;
        Ok(out)
    }

    /// `? p ?` → `(sub, obj)` pairs, sorted.
    pub fn try_so_by_p(&self, p: PredId) -> io::Result<Vec<(EntityLiteralId, EntityLiteralId)>> {
        let pairs = self.stat(p).0 as usize;
        if pairs >= MADE_MIN {
            // A long list is read and sorted faster as one that is made in
            // pieces. (Where that fails, the reader below says why; and it does
            // not mind statistics that are wrong.)
            let mut list = Making::new(pairs);
            let made = list.work(usize::MAX, &mut |from, most, into| {
                Ok((self.try_pairs_by_object(p, from, most, into)?, 0))
            });
            if let Ok(true) = made {
                return Ok(list.into_list());
            }
        }
        // POS key = (p, o, s): the scan yields (o, s) order; sort to (s, o).
        let mut keys = with_hint(self.stat(p).0.into());
        io(scan_keys(
            &self.pos,
            &self.read_pager(),
            &be32(p),
            12,
            |k| {
                keys.push(pack(id_at(k, 8), id_at(k, 4)));
            },
        ))?;
        Ok(sorted_pairs(keys))
    }

    /// The pairs `(sub, obj)` of `p` in the order of the POS tree, by object, from
    /// `from`, an object and a subject, on: `most` of them and those that follow
    /// in the same leaf, put behind the ones in `into`. Whether there may be
    /// more. The pages are read past the page cache, which a long list would
    /// fill; only the way to the first leaf, and that leaf, go through it.
    pub(crate) fn try_pairs_by_object(
        &self,
        p: PredId,
        from: (EntityLiteralId, EntityLiteralId),
        most: usize,
        into: &mut Vec<(EntityLiteralId, EntityLiteralId)>,
    ) -> io::Result<bool> {
        let (pager, key) = (self.read_pager(), key3(p, from.0, from.1));
        io(self
            .pos
            .pass_keys(&pager, &key, &be32(p), u64::MAX, most, |entries| {
                // POS key = (p, o, s), between the lengths of the key and the
                // value.
                into.extend(
                    entries
                        .iter()
                        .map(|&[_, _, _, _, _, _, triple @ .., _, _]| {
                            let triple = u64::from_be_bytes(triple);
                            (triple as u32, (triple >> 32) as u32)
                        }),
                );
            }))
    }

    /// Hand the triples of predicate `p` to `f`, in the order of their objects:
    /// those of a leaf together. `f` has to [check](check_entries) the entries it
    /// looks at. `again`: nothing that is made of them is kept.
    fn pass_predicate(
        &self,
        pager: &Pager,
        p: PredId,
        again: bool,
        f: impl FnMut(&[PosEntry]) -> Result<()>,
    ) -> io::Result<()> {
        let (prefix, keys) = (be32(p), self.stat(p).0.into());
        let (reach, all) = (Reach { keys, again }, usize::MAX);
        io(self.pos.pass_leaves(pager, &prefix, &prefix, reach, all, f))?;
        Ok(())
    }

    /// Hand the objects of predicate `p`, ascending, to `f`, each with the first
    /// of its triples in the index and how many it has. One that has many may
    /// come in several pieces, one after the other. `again`: nothing that is made
    /// of them is kept.
    fn pass_objects(
        &self,
        pager: &Pager,
        p: PredId,
        again: bool,
        mut f: impl FnMut(&PosEntry, usize),
    ) -> io::Result<()> {
        let (triples, _, objects) = self.stat(p);
        let long = u64::from(objects) * LONG_RUN <= triples.into();
        self.pass_predicate(pager, p, again, |entries| {
            for_each_object_run(entries, long, &mut f)
        })
    }

    /// Distinct subjects of predicate `p`, ascending. They come in the order of
    /// the objects: marked in a bit map of the entities where the triples are
    /// not too few for one, else sorted.
    pub fn try_subs_by_p(&self, p: PredId) -> io::Result<Vec<EntityLiteralId>> {
        let (num, distinct, _) = self.stat(p);
        let mut subjects = SeenIds::new(num, self.entity_count);
        let again = too_short_to_keep(distinct);
        self.pass_predicate(&self.read_pager(), p, again, |entries| {
            check_entries(entries)?;
            entries.iter().for_each(|e| subjects.add(subject_of(e)));
            Ok(())
        })?;
        Ok(subjects.into_sorted(distinct))
    }

    /// Distinct objects of predicate `p`, ascending (POS order needs no
    /// sort): from each object's first key to the next object's by a search
    /// from the root when the objects are few for the predicate's leaves,
    /// else one pass over those leaves.
    pub fn try_objs_by_p(&self, p: PredId) -> io::Result<Vec<EntityLiteralId>> {
        let objects = self.stat(p).2;
        let mut out: Vec<u32> = with_hint(objects.into());
        let pager = self.read_pager();
        if !self.seeks_objects(p) {
            self.pass_objects(&pager, p, too_short_to_keep(objects), |first, _| {
                let o = object_of(first);
                if out.last() != Some(&o) {
                    out.push(o);
                }
            })?;
            return Ok(out);
        }
        let mut cursor = io(self.pos.cursor_ge(&pager, &be32(p)))?;
        let mut from = Some(0u32);
        while let Some(next) = from {
            let key = cat(p, next);
            if !io(cursor.seek_in_leaf(&key))? {
                cursor = io(self.pos.cursor_ge(&pager, &key))?;
            }
            let Some((k, _)) = io(cursor.next_entry(&pager))? else {
                break;
            };
            if k.len() != 12 {
                return io(Err(malformed("an index key has the wrong length")));
            }
            if id_at(k, 0) != p {
                break;
            }
            let o = id_at(k, 4);
            if o < next {
                return io(Err(malformed("index keys out of order")));
            }
            out.push(o);
            from = o.checked_add(1);
        }
        Ok(out)
    }

    /// Whether [`try_objs_by_p`](Self::try_objs_by_p) searches for each
    /// object of `p`: a search reads about as many pages as a thousand keys
    /// of the predicate fill.
    fn seeks_objects(&self, p: PredId) -> bool {
        let (num, _, objects) = self.stat(p);
        u64::from(objects) * 1024 < u64::from(num)
    }

    /// What [`try_objs_by_p`](Self::try_objs_by_p) costs for `p`, in entries
    /// of a posting list handed out (a search counts as 64, a triple that a pass
    /// over leaves goes by as a quarter).
    pub(crate) fn objs_by_p_cost(&self, p: PredId) -> u64 {
        let (num, _, objects) = self.stat(p);
        if self.seeks_objects(p) {
            u64::from(objects) * 64
        } else {
            u64::from(objects) + u64::from(num) / 4
        }
    }

    /// Whether [`objs_by_p_within`](TripleSource::objs_by_p_within) lists
    /// the objects of `p`.
    pub(crate) fn lists_objects_within(&self, p: PredId, max_ids: usize, budget: u64) -> bool {
        self.pred_object_count(p) <= max_ids && self.objs_by_p_cost(p) <= budget
    }

    /// The triples of predicate `p` counted by object, ascending: one pass
    /// over the predicate's POS leaves, whose keys `(p, o, s)` hold each
    /// object's subjects one after the other, ascending — so the first key of
    /// a run holds its smallest subject.
    pub fn try_object_counts(&self, p: PredId) -> io::Result<ObjectCounts> {
        let mut runs: Vec<ObjectRun> = with_hint(self.stat(p).2.into());
        self.pass_objects(&self.read_pager(), p, false, |first, n| {
            let (obj, n) = (object_of(first), n as u32);
            match runs.last_mut() {
                // An object goes on in the next leaf.
                Some(run) if run.obj == obj => run.count = run.count.saturating_add(n),
                _ => runs.push(ObjectRun {
                    obj,
                    count: n,
                    first_sub: subject_of(first),
                }),
            }
        })?;
        Ok(ObjectCounts {
            runs,
            first_subs: true,
        })
    }

    /// Every id used as a subject, ascending: one streaming pass over SPO.
    pub fn try_subject_keys(&self) -> io::Result<Vec<EntityLiteralId>> {
        let mut out: Vec<u32> = with_hint(self.distinct_subj.into());
        io(scan_keys(&self.spo, &self.read_pager(), &[], 12, |k| {
            let s = id_at(k, 0);
            if out.last() != Some(&s) {
                out.push(s);
            }
        }))?;
        Ok(out)
    }

    /// Every id used as an object, ascending: one streaming pass over OSP.
    pub fn try_object_keys(&self) -> io::Result<Vec<EntityLiteralId>> {
        let mut out: Vec<u32> = with_hint(self.distinct_obj.into());
        io(scan_keys(&self.osp, &self.read_pager(), &[], 12, |k| {
            let o = id_at(k, 0);
            if out.last() != Some(&o) {
                out.push(o);
            }
        }))?;
        Ok(out)
    }

    /// Every triple in SPO order (the cheapest full scan).
    pub fn try_iter_spo(&self) -> io::Result<Vec<IdTriple>> {
        let mut out = with_hint(self.triple_count);
        io(scan_keys(&self.spo, &self.read_pager(), &[], 12, |k| {
            out.push(IdTriple::new(id_at(k, 0), id_at(k, 4), id_at(k, 8)));
        }))?;
        Ok(out)
    }

    /// Every triple in the contract order `(p, s, o)`: the SPO scan, then a
    /// stable bucketing by predicate (within a predicate, SPO order already is
    /// `(s, o)` order), so no comparison sort runs.
    pub fn try_iter_all(&self) -> io::Result<Vec<IdTriple>> {
        let spo = self.try_iter_spo()?;
        let np = spo.iter().map(|t| t.pred as usize + 1).max().unwrap_or(0);
        let mut start = vec![0usize; np + 1];
        for t in &spo {
            start[t.pred as usize + 1] += 1;
        }
        for i in 0..np {
            start[i + 1] += start[i];
        }
        let mut out = vec![IdTriple::new(0, 0, 0); spo.len()];
        for t in spo {
            let slot = &mut start[t.pred as usize];
            out[*slot] = t;
            *slot += 1;
        }
        Ok(out)
    }

    /// The smallest predicate id `>= from` that has a triple: one POS seek.
    pub(crate) fn try_next_predicate(&self, from: PredId) -> io::Result<Option<PredId>> {
        let pager = self.read_pager();
        let mut cursor = io(self.pos.cursor_ge(&pager, &be32(from)))?;
        match io(cursor.next_entry(&pager))? {
            None => Ok(None),
            Some((k, _)) if k.len() == 12 => Ok(Some(id_at(k, 0))),
            Some(_) => Err(to_io(malformed("an index key has the wrong length"))),
        }
    }

    /// Visit the `(s, o)` pairs of predicate `p` in the order of
    /// [`try_so_by_p`](Self::try_so_by_p), without reading the predicate's
    /// POS range: from subject to subject through the SPO tree, passing over
    /// the ones that do not have `p`. What the walk does is charged to
    /// `walk`, in the unit of
    /// [`pair_list_cost`](TripleSource::pair_list_cost), before the pairs of
    /// a subject are visited; when its budget is spent it stops between two
    /// subjects — or within one, whose objects are read [`WALK_RUN`] at a
    /// time. `cancelled` is asked every [`WALK_POLL`] steps, whether or not
    /// a pair was found; the walk stops as if the visitor had broken it.
    /// Neither is called with the pager locked.
    ///
    /// Subjects are numbered as they were loaded, so the ones that have `p`
    /// may well start behind many that do not (all the works of a catalogue
    /// before its authors). A walk that finds none for a while looks how far
    /// it still has to go
    /// ([`first_subject_guess`](Self::first_subject_guess)), and gives up if
    /// it will not get there.
    pub(crate) fn try_walk_so_by_p(
        &self,
        p: PredId,
        walk: &mut Walk,
        cancelled: &dyn Fn() -> bool,
        f: &mut PairVisitor<'_>,
    ) -> io::Result<WalkEnd> {
        let start = walk.first;
        let mut last = None;
        // The smallest key the walk has not passed; `None` past the last one.
        let mut next: Option<SpoKey> = Some((start, p, 0));
        // The leaf the walk stands in, and the entry read from it last; as of
        // this write generation of the pager (see [`SpoWalk`]).
        let mut cursor: Option<(LeafCursor, SpoKey)> = None;
        let mut generation = 0;
        let mut run: Vec<u32> = Vec::new();
        let mut step = 0u64;
        while let Some(at) = next {
            step += 1;
            if walk.left() == 0 {
                return Ok(WalkEnd::Cut(last));
            }
            if step.is_multiple_of(WALK_POLL) && cancelled() {
                return Ok(WalkEnd::Stopped);
            }
            if step == WALK_LOST && last.is_none() {
                let guess = io(self.first_subject_guess(p))?;
                let (passed, ahead) = (at.0 - start, guess.saturating_sub(at.0));
                let there = u128::from(walk.spent) * u128::from(ahead);
                if there > u128::from(walk.left()) * u128::from(passed) {
                    return Ok(WalkEnd::Cut(None));
                }
            }
            run.clear();
            let sub = {
                let pager = self.read_pager();
                if generation != pager.write_generation() {
                    generation = pager.write_generation();
                    cursor = None;
                }
                let reads = Pager::file_reads();
                let key = key3(at.0, at.1, at.2);
                let mut spent = 0;
                // The first entry at or above `at`: the one read last, one
                // ahead in the same leaf, or the tree is searched for it.
                let (mut leaf, first) = match cursor.take() {
                    Some((leaf, k)) if k >= at => (leaf, Some(k)),
                    here => {
                        let mut leaf = here.map(|(leaf, _)| leaf);
                        let ahead = match &mut leaf {
                            Some(leaf) => io(leaf.seek_in_leaf(&key))?,
                            None => false,
                        };
                        let mut leaf = match leaf {
                            Some(leaf) if ahead => leaf,
                            _ => io(self.spo.cursor_ge(&pager, &key))?,
                        };
                        spent += if ahead {
                            WALK_STEP_COST
                        } else {
                            WALK_SEEK_COST
                        };
                        let k = io(next_spo(&mut leaf, &pager))?;
                        (leaf, k)
                    }
                };
                let Some(mut k) = first else {
                    return Ok(WalkEnd::Done);
                };
                if k < at {
                    return Err(to_io(malformed("index keys out of order")));
                }
                let s = k.0;
                let mut ends = k.1 != p;
                while !ends {
                    run.push(k.2);
                    let Some(entry) = io(next_spo(&mut leaf, &pager))? else {
                        break;
                    };
                    if entry <= k {
                        return Err(to_io(malformed("index keys out of order")));
                    }
                    k = entry;
                    ends = (k.0, k.1) != (s, p) || run.len() >= WALK_RUN;
                }
                spent += run.len() as u64 * WALK_PAIR_COST;
                spent += (Pager::file_reads() - reads) * WALK_PAGE_COST;
                walk.spent = walk.spent.saturating_add(spent);
                next = match run.last() {
                    // This subject starts below `p`.
                    None if k.1 < p => Some((s, p, 0)),
                    // The run goes on: with this entry.
                    Some(_) if ends && (k.0, k.1) == (s, p) => Some(k),
                    _ => s.checked_add(1).map(|s| (s, p, 0)),
                };
                cursor = Some((leaf, k));
                s
            };
            if last.is_none() && !run.is_empty() {
                walk.first = sub;
            }
            for &o in &run {
                last = Some((sub, o));
                if f(sub, o).is_break() {
                    return Ok(WalkEnd::Stopped);
                }
            }
        }
        Ok(WalkEnd::Done)
    }

    /// About where the subjects of predicate `p` start, told by a sample of
    /// its entries in the POS tree: a few subjects of its first object, and of
    /// objects ever farther from it (the ids of subjects and objects may well
    /// go up, or down, together). The start is taken to lie before the least
    /// of them as far as they lie from one another.
    fn first_subject_guess(&self, p: PredId) -> Result<EntityLiteralId> {
        const SUBJECTS: usize = 4;
        let pager = self.read_pager();
        let (mut min, mut max) = (EntityLiteralId::MAX, 0);
        let (mut object, mut first) = (0, None);
        let mut objects = 0u32;
        while objects < 32 {
            let mut cursor = self.pos.cursor_ge(&pager, &cat(p, object))?;
            let mut last = None;
            for _ in 0..SUBJECTS {
                match cursor.next_entry(&pager)? {
                    Some((k, _)) if k.len() == 12 && id_at(k, 0) == p => {
                        let (o, s) = (id_at(k, 4), id_at(k, 8));
                        (min, max) = (min.min(s), max.max(s));
                        last = Some(o);
                    }
                    _ => break,
                }
            }
            let Some(last) = last else { break };
            let first = *first.get_or_insert(last);
            let next = first.checked_add(1 << objects).map(|o| o.max(last));
            let Some(next) = next.and_then(|o| o.checked_add(1)) else {
                break;
            };
            object = next;
            objects += 1;
        }
        Ok(match objects {
            0 => 0,
            n => min.saturating_sub((max - min) / n),
        })
    }

    /// One pass of [`try_for_each_triple`](Self::try_for_each_triple): from
    /// one POS seek, the first predicate `>= from` that has a triple and the
    /// predicates after it for as long as their statistics say all of them
    /// together hold at most `max` triples — so a predicate larger than that
    /// is read alone — each with its pairs sorted to `(s, o)` as
    /// [`try_so_by_p`](Self::try_so_by_p) sorts them; and the predicate the
    /// next pass starts from (`None` at the end of the store). The keys are
    /// read in one sweep under the read lock and sorted after it is released.
    pub(crate) fn try_triple_pass(&self, from: PredId, max: usize) -> io::Result<TriplePass> {
        let mut groups: Vec<(PredId, Vec<u64>)> = Vec::new();
        let mut held = 0usize;
        let mut next = None;
        {
            let pager = self.read_pager();
            let mut cursor = io(self.pos.cursor_ge(&pager, &be32(from)))?;
            while let Some((k, _)) = io(cursor.next_entry(&pager))? {
                if k.len() != 12 {
                    return Err(to_io(malformed("an index key has the wrong length")));
                }
                let p = id_at(k, 0);
                let last = groups.last().map(|g| g.0);
                if last != Some(p) {
                    // Keys must ascend; a damaged tree must not loop.
                    if p < from || last.is_some_and(|l| p < l) {
                        return Err(to_io(malformed("index keys out of order")));
                    }
                    let card = usize::try_from(self.stat(p).0).unwrap_or(usize::MAX);
                    if last.is_some() && held.saturating_add(card) > max {
                        next = Some(p);
                        break;
                    }
                    held = held.saturating_add(card);
                    groups.push((p, with_hint(self.stat(p).0.into())));
                }
                if let Some((_, keys)) = groups.last_mut() {
                    keys.push(pack(id_at(k, 8), id_at(k, 4)));
                }
            }
        }
        let groups = groups
            .into_iter()
            .map(|(p, keys)| (p, sorted_pairs(keys)))
            .collect();
        Ok((groups, next))
    }

    /// [`try_iter_all`](Self::try_iter_all) — every triple in `(p, s, o)`
    /// order — handed to `f` until it breaks (`Ok(Break)` then), a pass at a
    /// time: one POS seek reads either one predicate, sorted as
    /// [`try_so_by_p`](Self::try_so_by_p) sorts it, or a run of small
    /// predicates that their statistics say hold at most 2048 triples
    /// together; so a visitor that stops early reads only the passes it
    /// reached, at most one pass is held, and a store of many small
    /// predicates costs one seek per pass rather than two per predicate. No
    /// lock is held while `f` runs. Run to the end this reads the triples in
    /// POS order and sorts each predicate's, where `try_iter_all` reads the
    /// SPO tree once and buckets — somewhat slower, but it never holds all
    /// the triples (twice) in memory.
    pub fn try_for_each_triple(
        &self,
        f: &mut crate::store::TripleVisitor<'_>,
    ) -> io::Result<ControlFlow<()>> {
        let mut from = Some(0);
        while let Some(start) = from {
            let (pass, next) = self.try_triple_pass(start, TRIPLE_PASS)?;
            for (p, pairs) in pass {
                for (s, o) in pairs {
                    if f(IdTriple::new(s, p, o)).is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            from = next;
        }
        Ok(ControlFlow::Continue(()))
    }

    pub fn try_triple_count(&self) -> io::Result<u64> {
        Ok(self.triple_count)
    }
    /// Exact number of distinct subjects.
    pub fn try_distinct_subjects(&self) -> io::Result<usize> {
        Ok(self.distinct_subj as usize)
    }
    /// Exact number of distinct objects.
    pub fn try_distinct_objects(&self) -> io::Result<usize> {
        Ok(self.distinct_obj as usize)
    }
    /// Number of predicates with at least one triple.
    pub fn try_num_predicates(&self) -> io::Result<usize> {
        Ok(self.nonempty_preds)
    }
    pub fn try_pred_card(&self, p: PredId) -> io::Result<usize> {
        Ok(self.pred_num(p))
    }
    pub fn try_pred_distinct_subj(&self, p: PredId) -> io::Result<usize> {
        Ok(self.pred_subject_count(p))
    }
    pub fn try_pred_distinct_obj(&self, p: PredId) -> io::Result<usize> {
        Ok(self.pred_object_count(p))
    }

    // ---- exact counts without materializing (C1) -------------------------

    fn count(&self, tree: &BTree, prefix: &[u8]) -> io::Result<u64> {
        io(tree.count_prefix(&self.read_pager(), prefix)).map(|n| n as u64)
    }

    /// `len(po_by_s(s))`.
    pub fn try_count_po_by_s(&self, s: EntityLiteralId) -> io::Result<u64> {
        self.count(&self.spo, &be32(s))
    }
    /// `len(o_by_sp(s, p))`.
    pub fn try_count_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> io::Result<u64> {
        self.count(&self.spo, &cat(s, p))
    }
    /// `len(p_by_so(s, o))`.
    pub fn try_count_p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> io::Result<u64> {
        self.count(&self.osp, &cat(o, s))
    }
    /// `len(ps_by_o(o))`.
    pub fn try_count_ps_by_o(&self, o: EntityLiteralId) -> io::Result<u64> {
        self.count(&self.osp, &be32(o))
    }
    /// `len(s_by_po(p, o))`.
    pub fn try_count_s_by_po(&self, p: PredId, o: EntityLiteralId) -> io::Result<u64> {
        self.count(&self.pos, &cat(p, o))
    }
    fn count_within(&self, tree: &BTree, prefix: &[u8], limit: u64) -> io::Result<u64> {
        io(tree.count_prefix_within(&self.read_pager(), prefix, limit))
    }

    /// [`try_count_o_by_sp`](Self::try_count_o_by_sp) if it is at most
    /// `limit`, else `limit + 1`: stops reading once it is past `limit`.
    pub fn try_count_o_by_sp_within(
        &self,
        s: EntityLiteralId,
        p: PredId,
        limit: u64,
    ) -> io::Result<u64> {
        self.count_within(&self.spo, &cat(s, p), limit)
    }
    /// [`try_count_s_by_po`](Self::try_count_s_by_po) if it is at most
    /// `limit`, else `limit + 1`: stops reading once it is past `limit`.
    pub fn try_count_s_by_po_within(
        &self,
        p: PredId,
        o: EntityLiteralId,
        limit: u64,
    ) -> io::Result<u64> {
        self.count_within(&self.pos, &cat(p, o), limit)
    }

    /// `len(so_by_p(p))`, from the maintained statistics.
    pub fn try_count_so_by_p(&self, p: PredId) -> io::Result<u64> {
        Ok(u64::from(self.stat(p).0))
    }

    /// `len(po_by_s(s))`; a read error counts as an empty range (like the
    /// legacy [`TripleSource`] impl).
    pub fn count_po_by_s(&self, s: EntityLiteralId) -> u64 {
        self.try_count_po_by_s(s).unwrap_or(0)
    }
    /// `len(o_by_sp(s, p))` (0 on a read error).
    pub fn count_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> u64 {
        self.try_count_o_by_sp(s, p).unwrap_or(0)
    }
    /// `len(p_by_so(s, o))` (0 on a read error).
    pub fn count_p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> u64 {
        self.try_count_p_by_so(s, o).unwrap_or(0)
    }
    /// `len(ps_by_o(o))` (0 on a read error).
    pub fn count_ps_by_o(&self, o: EntityLiteralId) -> u64 {
        self.try_count_ps_by_o(o).unwrap_or(0)
    }
    /// `len(s_by_po(p, o))` (0 on a read error).
    pub fn count_s_by_po(&self, p: PredId, o: EntityLiteralId) -> u64 {
        self.try_count_s_by_po(p, o).unwrap_or(0)
    }
    /// `len(so_by_p(p))`.
    pub fn count_so_by_p(&self, p: PredId) -> u64 {
        u64::from(self.stat(p).0)
    }

    /// Number of distinct predicates among `po_by_s(s)`.
    pub fn try_distinct_p_of_s(&self, s: EntityLiteralId) -> io::Result<u64> {
        let (mut n, mut last) = (0u64, None);
        io(scan_keys(
            &self.spo,
            &self.read_pager(),
            &be32(s),
            12,
            |k| {
                let p = id_at(k, 4);
                if last != Some(p) {
                    n += 1;
                    last = Some(p);
                }
            },
        ))?;
        Ok(n)
    }

    /// Number of distinct predicates among `ps_by_o(o)`.
    pub fn try_distinct_p_of_o(&self, o: EntityLiteralId) -> io::Result<u64> {
        let mut ps: Vec<u32> = Vec::new();
        io(scan_keys(
            &self.osp,
            &self.read_pager(),
            &be32(o),
            12,
            |k| {
                ps.push(id_at(k, 8));
            },
        ))?;
        ps.sort_unstable();
        ps.dedup();
        Ok(ps.len() as u64)
    }

    /// Number of distinct predicates of subject `s` (0 on a read error).
    pub fn distinct_p_of_s(&self, s: EntityLiteralId) -> u64 {
        self.try_distinct_p_of_s(s).unwrap_or(0)
    }

    /// Number of distinct predicates of object `o` (0 on a read error).
    pub fn distinct_p_of_o(&self, o: EntityLiteralId) -> u64 {
        self.try_distinct_p_of_o(o).unwrap_or(0)
    }

    /// Whether `id` is the subject of some triple; a read error is returned
    /// (for callers that report it, such as `DiskTriples`).
    pub fn try_has_subject(&self, id: EntityLiteralId) -> io::Result<bool> {
        io(self.spo.prefix_exists(&self.read_pager(), &be32(id)))
    }

    /// Whether `id` is the object of some triple; a read error is returned.
    pub fn try_has_object(&self, id: EntityLiteralId) -> io::Result<bool> {
        io(self.osp.prefix_exists(&self.read_pager(), &be32(id)))
    }

    /// Whether predicate `p` has some triple; a read error is returned.
    pub fn try_has_predicate(&self, p: PredId) -> io::Result<bool> {
        io(self.pos.prefix_exists(&self.read_pager(), &be32(p)))
    }

    /// Whether the quad `(g, t)` is stored in the named-graph index.
    pub fn try_quad_exists(&self, g: EntityLiteralId, t: IdTriple) -> io::Result<bool> {
        io(self
            .gspo
            .contains(&self.read_pager(), &key4(g, t.sub, t.pred, t.obj)))
    }

    /// Whether `id` is the subject of some triple. `true` on a read error:
    /// never free an id when in doubt.
    pub fn has_subject(&self, id: EntityLiteralId) -> bool {
        self.spo
            .prefix_exists(&self.read_pager(), &be32(id))
            .unwrap_or(true)
    }

    /// Whether `id` is the object of some triple (`true` on a read error).
    pub fn has_object(&self, id: EntityLiteralId) -> bool {
        self.osp
            .prefix_exists(&self.read_pager(), &be32(id))
            .unwrap_or(true)
    }

    /// Whether predicate `p` has some triple (`true` on a read error).
    pub fn has_predicate(&self, p: PredId) -> bool {
        self.pos
            .prefix_exists(&self.read_pager(), &be32(p))
            .unwrap_or(true)
    }

    /// One merged, streaming pass over SPO and OSP for VS-tree (re)builds:
    /// `f(entity, out_edges, in_edges)` for every entity that is a subject or
    /// an entity object, in ascending id order, where `out_edges` are its
    /// `(p, o)` pairs (= `po_by_s`) and `in_edges` its `(p, s)` pairs
    /// (= `ps_by_o`), both sorted. Literal objects are not visited (the VS-tree
    /// indexes entities only). `f` may stop the pass with
    /// [`ControlFlow::Break`]. Holds the pager read lock for the whole pass.
    pub fn for_each_entity_adjacency(
        &self,
        mut f: impl FnMut(
            EntityLiteralId,
            &[(PredId, EntityLiteralId)],
            &[(PredId, EntityLiteralId)],
        ) -> ControlFlow<()>,
    ) -> io::Result<()> {
        let pager = self.read_pager();
        let mut spo = io(self.spo.cursor_ge(&pager, &[]))?;
        let mut osp = io(self.osp.cursor_ge(&pager, &[]))?;
        let next = |cur: &mut super::bptree::LeafCursor| -> io::Result<Option<[u32; 3]>> {
            match io(cur.next_entry(&pager))? {
                None => Ok(None),
                Some((k, _)) if k.len() == 12 => Ok(Some([id_at(k, 0), id_at(k, 4), id_at(k, 8)])),
                Some(_) => Err(to_io(malformed("an index key has the wrong length"))),
            }
        };
        // OSP keys of literal objects sort after every entity object.
        let next_entity_obj =
            |cur: &mut super::bptree::LeafCursor| -> io::Result<Option<[u32; 3]>> {
                Ok(next(cur)?.filter(|k| !is_literal_id(k[0])))
            };
        let mut s_head = next(&mut spo)?;
        let mut o_head = next_entity_obj(&mut osp)?;
        let (mut out, mut inn) = (Vec::new(), Vec::new());
        loop {
            let id = match (s_head, o_head) {
                (None, None) => return Ok(()),
                (Some(a), None) => a[0],
                (None, Some(b)) => b[0],
                (Some(a), Some(b)) => a[0].min(b[0]),
            };
            out.clear();
            inn.clear();
            while let Some(k) = s_head.filter(|k| k[0] == id) {
                out.push((k[1], k[2]));
                s_head = next(&mut spo)?;
            }
            while let Some(k) = o_head.filter(|k| k[0] == id) {
                inn.push((k[2], k[1]));
                o_head = next_entity_obj(&mut osp)?;
            }
            inn.sort_unstable();
            if f(id, &out, &inn).is_break() {
                return Ok(());
            }
        }
    }

    // ---- legacy access patterns (crate `Result`, contract order) ---------

    pub fn exists(&self, s: EntityLiteralId, p: PredId, o: EntityLiteralId) -> Result<bool> {
        self.try_exists(s, p, o).map_err(GStoreError::Io)
    }

    /// `s ? ?` → `(pred, obj)` pairs (sorted by (pred, obj)).
    pub fn po_by_s(&self, s: EntityLiteralId) -> Result<Vec<(PredId, EntityLiteralId)>> {
        self.try_po_by_s(s).map_err(GStoreError::Io)
    }

    /// `s p ?` → objects (see [`try_o_by_sp`](Self::try_o_by_sp)).
    pub fn o_by_sp(&self, s: EntityLiteralId, p: PredId) -> Result<Vec<EntityLiteralId>> {
        self.try_o_by_sp(s, p).map_err(GStoreError::Io)
    }

    /// `? p o` → subjects.
    pub fn s_by_po(&self, p: PredId, o: EntityLiteralId) -> Result<Vec<EntityLiteralId>> {
        self.try_s_by_po(p, o).map_err(GStoreError::Io)
    }

    /// `? p ?` → `(sub, obj)` pairs, sorted.
    pub fn so_by_p(&self, p: PredId) -> Result<Vec<(EntityLiteralId, EntityLiteralId)>> {
        self.try_so_by_p(p).map_err(GStoreError::Io)
    }

    /// `? ? o` → `(pred, sub)` pairs, sorted.
    pub fn ps_by_o(&self, o: EntityLiteralId) -> Result<Vec<(PredId, EntityLiteralId)>> {
        self.try_ps_by_o(o).map_err(GStoreError::Io)
    }

    /// `s ? o` → predicates linking subject to object.
    pub fn p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> Result<Vec<PredId>> {
        self.try_p_by_so(s, o).map_err(GStoreError::Io)
    }

    /// Every triple, in `(p, s, o)` order.
    pub fn iter_all(&self) -> Result<Vec<IdTriple>> {
        self.try_iter_all().map_err(GStoreError::Io)
    }

    // ---- VList value compaction (gStore value lists) ----------------------

    /// Build (or rebuild) the VList-compressed `(sub, pred) → objects` index from
    /// the authoritative SPO index, then mark the store compacted so `o_by_sp`
    /// reads it. Each group's sorted object list is delta+varint encoded (see
    /// [`vlist`]), trading many tiny per-triple keys for one compact
    /// value per `(sub, pred)`. A group whose encoding fits in
    /// `MAX_INLINE_VLIST_BYTES` is stored inline; a larger one spills into an
    /// [`overflow`] page chain (gStore's VList large-block file), so arbitrarily
    /// long posting lists — e.g. a hub subject or a dense predicate — compress and
    /// round-trip on disk rather than being skipped.
    ///
    /// Any subsequent insert/delete clears the compacted flag, so the index is a
    /// read-side optimization that never returns stale data. Each step is its
    /// own operation: a crash midway leaves the flag clear (reads use SPO).
    pub fn compact(&mut self) -> Result<()> {
        // 0. Mark the index stale up-front: if a crash interrupts the rebuild
        //    below, the next open falls back to the authoritative SPO scan.
        self.write_op(|st, pager| {
            st.compacted = false;
            pager.set_root(ROOT_COMPACTED, 0);
            Ok(())
        })?;

        // 1. Drop any previous VList entries so vanished groups can't be read,
        //    freeing each overflow chain so its pages return to the free list.
        let stale: Vec<(Vec<u8>, Vec<u8>)> = {
            let guard = self.read_pager();
            self.sp2o_vlist.iter_all(&guard)?
        };
        for (k, v) in &stale {
            self.write_op(|st, pager| {
                if let Some(head) = overflow_head(v) {
                    overflow::free_chain(pager, head)?;
                }
                st.sp2o_vlist.delete(pager, k)?;
                Ok(())
            })?;
        }

        // 2. Group the SPO index by (sub, pred); each group's objects are already
        //    sorted ascending and distinct (SPO key order), ready for encoding.
        let all = self.try_iter_spo().map_err(GStoreError::Io)?;
        let mut i = 0;
        while i < all.len() {
            let (s, p) = (all[i].sub, all[i].pred);
            let mut objs = Vec::new();
            while i < all.len() && all[i].sub == s && all[i].pred == p {
                objs.push(all[i].obj);
                i += 1;
            }
            let enc = vlist::encode_u32s(&objs);
            self.write_op(|st, pager| {
                let rec = encode_vlist_record(pager, &enc)?;
                st.sp2o_vlist.insert(pager, &cat(s, p), &rec)
            })?;
        }

        // 3. Publish: reads may now use the VList index.
        self.write_op(|st, pager| {
            st.compacted = true;
            pager.set_root(ROOT_COMPACTED, 1);
            Ok(())
        })
    }

    /// Whether the VList-compressed index is currently valid (set by
    /// [`compact`](Self::compact), cleared by any write). Read from the shared
    /// header, so a read-only view sees its writer's changes at once.
    pub fn is_compacted(&self) -> bool {
        self.read_pager().root(ROOT_COMPACTED) != 0
    }

    /// Total allocated page count (for tests asserting no page leaks).
    #[cfg(test)]
    fn page_count_for_test(&self) -> u32 {
        self.read_pager().page_count()
    }

    /// Test aid: set the header's term counts (and this struct's), e.g. to
    /// pretend a space is full. Not flushed by itself.
    #[cfg(test)]
    fn set_term_counts_for_test(&mut self, e: Option<u32>, l: Option<u32>, p: Option<u32>) {
        let shared = Arc::clone(&self.pager);
        let mut pager = Pager::lock_write(&shared);
        for (slot, v) in [
            (ROOT_ENTITY_COUNT, e),
            (ROOT_LITERAL_COUNT, l),
            (ROOT_PRED_COUNT, p),
        ] {
            if let Some(v) = v {
                pager.set_root(slot, u64::from(v));
            }
        }
        self.sync_term_counts(&pager);
    }

    /// Logical (delta+varint) byte length of the stored VList value for `(s, p)`
    /// in the compressed index, or `None` if absent (not compacted / empty
    /// group). This is the encoded payload size whether the value is stored
    /// inline or in an [`overflow`] chain, so size/round-trip assertions are
    /// independent of where the bytes physically live.
    pub fn compact_value_len(&self, s: EntityLiteralId, p: PredId) -> Result<Option<usize>> {
        let pager = self.read_pager();
        self.sp2o_vlist
            .get_with(&pager, &cat(s, p), record_logical_len)
    }

    /// Whether the stored VList value for `(s, p)` uses an [`overflow`] page
    /// chain (i.e. its encoding exceeded `MAX_INLINE_VLIST_BYTES`). `None` if
    /// the group is absent from the compressed index. Exposes the inline/overflow
    /// decision for tests.
    pub fn compact_value_is_overflow(&self, s: EntityLiteralId, p: PredId) -> Result<Option<bool>> {
        let pager = self.read_pager();
        self.sp2o_vlist
            .get_with(&pager, &cat(s, p), |v| v.first() == Some(&OVERFLOW_TAG))
    }

    // ---- bridge to the in-memory engine ----------------------------------

    /// Reconstruct an in-memory [`Dictionary`] + [`TripleStore`] from disk.
    /// Ids are reassigned in the same order, so the reconstructed state is
    /// identical to having built in memory — allowing the existing query engine
    /// (and VS-tree) to run against a disk-built database.
    pub fn to_memory(&self) -> Result<(Dictionary, TripleStore)> {
        Ok((self.dictionary()?, self.default_graph_to_memory()?))
    }

    /// Reconstruct just the in-memory [`TripleStore`] of the default graph, in
    /// this store's ids. Like [`dictionary`](Self::dictionary) and
    /// [`named_to_memory`](Self::named_to_memory) it only reads, under the
    /// pager's read lock, so the three can run side by side on threads of their
    /// own (see [`second_reader`](Self::second_reader)).
    pub(crate) fn default_graph_to_memory(&self) -> Result<TripleStore> {
        let mut store = TripleStore::new();
        store.bulk_load(self.try_iter_spo().map_err(GStoreError::Io)?);
        Ok(store)
    }

    /// Reconstruct just the in-memory [`Dictionary`] (ids in disk order, so they
    /// line up with the on-disk triple indexes). One sequential pass over each
    /// `id2*` array (a directory page serves 32 ids).
    pub fn dictionary(&self) -> Result<Dictionary> {
        let pager = self.read_pager();
        let (entities, literals, preds) = self.header_term_counts(&pager);
        // Every id keeps its value: a freed id is a hole (free again in the
        // dictionary), so the terms line up with the triple indexes.
        let ent = load_slots(&self.id2entity, &pager, entities)?;
        let lit = load_slots(&self.id2literal, &pager, literals)?;
        let pred = load_slots(&self.id2predicate, &pager, preds)?;
        drop(pager);
        Dictionary::from_shared(ent, lit, pred)
    }

    /// Get (building once, then reusing) the out-of-core, read-only
    /// dictionary backend that shares this store's pager/page-cache, so reads
    /// keep reusing one materialized-string cache. It is current while its
    /// term counts equal the header's: a term interned since — by this store
    /// (`insert_keys`) or through a writable [`DiskDict`] on the same pager
    /// (Stream mode), which only bumps *that* backend's
    /// [`generation`](DiskTermSource::generation) — moves the header's count
    /// root, and the backend is rebuilt.
    fn disk_backing(&self) -> Arc<DiskDict> {
        let (state, generation, frees) = {
            let pager = self.read_pager();
            (
                Space::ALL.map(|s| {
                    let (a, f) = disk_dict::space_roots(&pager, s);
                    (a as usize, f as usize)
                }),
                pager.write_generation(),
                disk_dict::frees_ids(&pager),
            )
        };
        let mut cached = self
            .disk_dict
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((d, g)) = cached.as_ref() {
            // Current while the counts are the header's — ids only get added
            // then — and, on a file whose ids are freed and reused (where a
            // free and a reuse can leave the counts as they were), while no
            // page changed since it was built.
            if d.header_state() == state && (!frees || *g == generation) {
                return Arc::clone(d);
            }
        }
        let d = Arc::new(
            DiskDict::new(
                Arc::clone(&self.pager),
                self.entity2id,
                self.literal2id,
                self.predicate2id,
                self.id2entity,
                self.id2literal,
                self.id2predicate,
                state[0].0,
                state[1].0,
                state[2].0,
            )
            .with_free_counts(state.map(|s| s.1)),
        );
        *cached = Some((Arc::clone(&d), generation));
        d
    }

    /// An *out-of-core* [`Dictionary`] that resolves str↔id from the on-disk
    /// B+trees on demand (see [`DiskDict`]). Unlike [`dictionary`](Self::dictionary),
    /// which eagerly loads every string into RAM, this materializes only the terms
    /// actually looked up — letting a dictionary larger than RAM back a query.
    pub fn lazy_dictionary(&self) -> Dictionary {
        Dictionary::from_backing(self.disk_backing())
    }

    /// Number of dictionary strings currently resident in RAM via the lazy
    /// [`lazy_dictionary`](Self::lazy_dictionary) path (0 before any such query).
    /// A small value relative to [`entity_num`](Self::entity_num) proves the
    /// dictionary was *not* fully loaded.
    pub fn resident_string_count(&self) -> usize {
        self.disk_dict
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |(d, _)| d.resident_string_count())
    }

    /// Answer a SPARQL read query (SELECT/ASK/CONSTRUCT/DESCRIBE) by *streaming*
    /// matches directly from the on-disk indexes. Both the triple indexes **and**
    /// the dictionary are read on demand through the page cache: term→id lookups
    /// for query constants hit the dictionary B+trees per call, and id→str
    /// materialization of result rows fetches strings lazily (see
    /// [`lazy_dictionary`](Self::lazy_dictionary)). So a database whose dictionary
    /// alone exceeds RAM can still be queried without a full load (the
    /// [`to_memory`](Self::to_memory) path does materialize). Updates and the
    /// VS-tree filter are not available on this read-only streaming path.
    ///
    /// The query runs in its own read scope (contract C2) over a
    /// [`DiskSource`]: a read error of the
    /// triple indexes or of the out-of-core dictionary fails it, instead of
    /// answering partially.
    pub fn query(&self, sparql: &str) -> Result<QueryResult> {
        let dict = self.lazy_dictionary();
        let q = sparql::parse(sparql)?;
        let scope = ReadScope::enter();
        let source = DiskSource::new(self);
        let result = Evaluator::new(&dict, &source).evaluate(&q);
        if let Some(e) = scope.take_error() {
            return Err(GStoreError::Database(format!(
                "a read from the store failed while evaluating the query: {e}"
            )));
        }
        result
    }
}

/// Let the query engine evaluate directly against the on-disk store, *streaming*
/// the index ranges each pattern touches through the page cache rather than
/// materializing the whole graph in memory. Every method delegates to the
/// matching `try_*` (so answers come in the trait's contract order); a read
/// error degrades to an empty answer here and is *not* reported. The lazy
/// scans (`for_each_*`) keep the trait's defaults over these methods, so they
/// too see a failed read as an empty list. Evaluate over
/// [`DiskSource`] (as [`DiskStore::query`]
/// does) or `DiskTriples` to have read errors fail the statement (C2) — and
/// to have a full scan read a predicate, or a run of small ones, at a time
/// ([`try_for_each_triple`](DiskStore::try_for_each_triple)).
impl TripleSource for DiskStore {
    fn exists(&self, s: u32, p: u32, o: u32) -> bool {
        self.try_exists(s, p, o).unwrap_or(false)
    }
    fn po_by_s(&self, s: u32) -> Vec<(u32, u32)> {
        self.try_po_by_s(s).unwrap_or_default()
    }
    fn o_by_sp(&self, s: u32, p: u32) -> Vec<u32> {
        self.try_o_by_sp(s, p).unwrap_or_default()
    }
    fn p_by_so(&self, s: u32, o: u32) -> Vec<u32> {
        self.try_p_by_so(s, o).unwrap_or_default()
    }
    fn ps_by_o(&self, o: u32) -> Vec<(u32, u32)> {
        self.try_ps_by_o(o).unwrap_or_default()
    }
    fn s_by_po(&self, p: u32, o: u32) -> Vec<u32> {
        self.try_s_by_po(p, o).unwrap_or_default()
    }
    fn so_by_p(&self, p: u32) -> Vec<(u32, u32)> {
        self.try_so_by_p(p).unwrap_or_default()
    }
    fn subs_by_p(&self, p: u32) -> Vec<u32> {
        self.try_subs_by_p(p).unwrap_or_default()
    }
    fn objs_by_p(&self, p: u32) -> Vec<u32> {
        self.try_objs_by_p(p).unwrap_or_default()
    }
    fn subject_keys(&self) -> Vec<u32> {
        self.try_subject_keys().unwrap_or_default()
    }
    fn object_keys(&self) -> Vec<u32> {
        self.try_object_keys().unwrap_or_default()
    }
    fn triple_count(&self) -> u64 {
        DiskStore::triple_count(self)
    }
    // Maintained counters keep every statistic O(1) on the hot planning path,
    // and exact (they track the triples actually present, incrementally).
    fn distinct_subjects(&self) -> usize {
        self.distinct_subject_count()
    }
    fn distinct_objects(&self) -> usize {
        self.distinct_object_count()
    }
    fn num_predicates(&self) -> usize {
        self.nonempty_preds
    }
    fn pred_card(&self, p: u32) -> usize {
        self.pred_num(p)
    }
    fn pred_distinct_subj(&self, p: u32) -> usize {
        self.pred_subject_count(p)
    }
    fn pred_distinct_obj(&self, p: u32) -> usize {
        self.pred_object_count(p)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        self.try_iter_all().unwrap_or_default()
    }

    // C1 counts: the inherent versions count a key prefix (or read the
    // maintained statistics) instead of materializing the range. Each returns
    // exactly what the trait default returns over the methods above, and the
    // `has_*` ones answer `true` on a read error.
    fn count_po_by_s(&self, s: u32) -> u64 {
        DiskStore::count_po_by_s(self, s)
    }
    fn count_o_by_sp(&self, s: u32, p: u32) -> u64 {
        DiskStore::count_o_by_sp(self, s, p)
    }
    fn count_p_by_so(&self, s: u32, o: u32) -> u64 {
        DiskStore::count_p_by_so(self, s, o)
    }
    fn count_ps_by_o(&self, o: u32) -> u64 {
        DiskStore::count_ps_by_o(self, o)
    }
    fn count_s_by_po(&self, p: u32, o: u32) -> u64 {
        DiskStore::count_s_by_po(self, p, o)
    }
    fn count_so_by_p(&self, p: u32) -> u64 {
        DiskStore::count_so_by_p(self, p)
    }
    fn pair_list_cost(&self, p: u32) -> Option<u64> {
        Some(DiskStore::count_so_by_p(self, p).saturating_mul(PAIR_READ_COST))
    }
    fn object_counts(&self, p: u32, _first_subs: bool) -> Option<ObjectCounts> {
        self.try_object_counts(p).ok()
    }
    // (A failed bounded read is no answer.)
    fn count_s_by_po_within(&self, p: u32, o: u32, limit: u64) -> Option<u64> {
        self.try_count_s_by_po_within(p, o, limit).ok()
    }
    fn count_o_by_sp_within(&self, s: u32, p: u32, limit: u64) -> Option<u64> {
        self.try_count_o_by_sp_within(s, p, limit).ok()
    }
    fn objs_by_p_within(&self, p: u32, max_ids: usize, budget: u64) -> Option<Vec<u32>> {
        if !self.lists_objects_within(p, max_ids, budget) {
            return None;
        }
        self.try_objs_by_p(p).ok()
    }
    fn distinct_p_of_s(&self, s: u32) -> u64 {
        DiskStore::distinct_p_of_s(self, s)
    }
    fn distinct_p_of_o(&self, o: u32) -> u64 {
        DiskStore::distinct_p_of_o(self, o)
    }
    fn has_subject(&self, s: u32) -> bool {
        DiskStore::has_subject(self, s)
    }
    fn has_object(&self, o: u32) -> bool {
        DiskStore::has_object(self, o)
    }
    fn has_predicate(&self, p: u32) -> bool {
        DiskStore::has_predicate(self, p)
    }
}

/// Build a `sp2o_vlist` value record for an encoded VList: inline (tag + bytes)
/// when small enough, else an [`overflow`] chain written here, leaving only a
/// `[OVERFLOW_TAG][head][byte_len]` head-pointer record in the tree.
fn encode_vlist_record(pager: &mut Pager, enc: &[u8]) -> Result<Vec<u8>> {
    if enc.len() <= MAX_INLINE_VLIST_BYTES {
        let mut rec = Vec::with_capacity(1 + enc.len());
        rec.push(INLINE_TAG);
        rec.extend_from_slice(enc);
        Ok(rec)
    } else {
        let head = overflow::write_chain(pager, enc)?;
        let mut rec = Vec::with_capacity(9);
        rec.push(OVERFLOW_TAG);
        rec.extend_from_slice(&head.to_le_bytes());
        rec.extend_from_slice(&(enc.len() as u32).to_le_bytes());
        Ok(rec)
    }
}

/// Reassemble the encoded VList bytes from a `sp2o_vlist` value record, reading
/// an [`overflow`] chain when the record is a head pointer. A malformed record
/// (an unknown tag, a short head pointer, a length no chain of the file can
/// carry, a chain that ends before its length) is a corruption error (review
/// robust#11: it used to yield empty bytes, read as an empty list).
fn materialize_vlist(pager: &Pager, rec: &[u8]) -> Result<Vec<u8>> {
    match rec.first() {
        Some(&INLINE_TAG) => Ok(rec[1..].to_vec()),
        Some(&OVERFLOW_TAG) if rec.len() >= 9 => {
            let head = u32::from_le_bytes(rec[1..5].try_into().unwrap());
            let len = u32::from_le_bytes(rec[5..9].try_into().unwrap()) as usize;
            // The length comes from the file too. A chain holds each page
            // once, so it carries at most the file's pages' payload; a
            // larger length (with a damaged chain that cycles, `read_chain`
            // would follow it for up to 4 GiB) is refused before reading.
            let most = (pager.page_count() as usize).saturating_mul(overflow::CHAIN_PAYLOAD);
            if len > most {
                return Err(malformed(&format!(
                    "a VList overflow record of {len} bytes in a file of {} pages",
                    pager.page_count()
                )));
            }
            let bytes = overflow::read_chain(pager, head, len)?;
            if bytes.len() != len {
                return Err(malformed(&format!(
                    "a VList overflow chain from page {head} that ends after {} of its {len} bytes",
                    bytes.len()
                )));
            }
            Ok(bytes)
        }
        Some(&tag) => Err(malformed(&format!(
            "a VList record with tag {tag} and {} bytes",
            rec.len()
        ))),
        None => Err(malformed("an empty VList record")),
    }
}

/// Logical (encoded) byte length carried by a `sp2o_vlist` value record,
/// regardless of inline vs overflow storage.
fn record_logical_len(rec: &[u8]) -> usize {
    match rec.first() {
        Some(&INLINE_TAG) => rec.len() - 1,
        Some(&OVERFLOW_TAG) if rec.len() >= 9 => {
            u32::from_le_bytes(rec[5..9].try_into().unwrap()) as usize
        }
        _ => 0,
    }
}

/// The overflow head page id of a `sp2o_vlist` value record, or `None` if the
/// record is inline (no chain to free).
fn overflow_head(rec: &[u8]) -> Option<super::pager::PageId> {
    if rec.first() == Some(&OVERFLOW_TAG) && rec.len() >= 5 {
        Some(u32::from_le_bytes(rec[1..5].try_into().unwrap()))
    } else {
        None
    }
}

/// How many triples a pass of
/// [`try_for_each_triple`](DiskStore::try_for_each_triple) reads together
/// when its predicates are small (by their statistics): a store of many
/// small predicates is read in passes of up to this many triples, one POS
/// seek each, instead of two seeks per predicate (review fix: a full scan
/// run to the end over many predicates of a few triples each was slower
/// than the one SPO sweep of `try_iter_all`). A predicate this large or
/// larger is read alone, as the first of its pass.
pub(crate) const TRIPLE_PASS: usize = 2048;

/// A pass of [`DiskStore::try_triple_pass`]: the predicates read, each with
/// its `(s, o)` pairs sorted, and the predicate the next pass starts from.
pub(crate) type TriplePass = (
    Vec<(PredId, Vec<(EntityLiteralId, EntityLiteralId)>)>,
    Option<PredId>,
);

/// Intern every string of `arr` in `0..n`, in id order (an absent id is
/// skipped, as the per-id loop this replaces did).
/// An empty `Vec` with room for `hint` elements when the allocator can give
/// it. Hints come from counters in the file (header roots, statistics
/// records), which a damaged file can make arbitrarily large: a reservation
/// that fails is skipped, and the vector grows as it fills, instead of the
/// allocation failure aborting the process.
/// Lists shorter than this are sorted by comparison; longer ones by radix.
const RADIX_MIN: usize = 512;

/// The list of a predicate of at least so many pairs is [made](Making) in one
/// go: one that a store keeps. (Measured, that takes a half to two thirds of the
/// time, whether its pages are cached or not. The pages of shorter ones, which
/// are read again and again, stay in the page cache.)
const MADE_MIN: usize = LIST_CACHE_MIN_LEN;

/// Sort `keys` ascending: a least-significant-digit radix sort over bytes,
/// skipping every byte position all keys share (ids are dense, so most high
/// bytes are), for long lists; the comparison sort below [`RADIX_MIN`]. The
/// result is exactly `sort_unstable()`'s. The posting lists `so_by_p`,
/// `ps_by_o` and `subs_by_p` come out of their index grouped by the other
/// component and are re-sorted into the contract order with it: linear time
/// instead of `n log n` comparisons of pairs (Stream mode's long lists).
fn radix_sort_u64(keys: &mut Vec<u64>) {
    let n = keys.len();
    if n < RADIX_MIN {
        keys.sort_unstable();
        return;
    }
    let mut hist = vec![[0usize; 256]; 8];
    for &k in keys.iter() {
        for (d, h) in hist.iter_mut().enumerate() {
            h[((k >> (d * 8)) & 0xff) as usize] += 1;
        }
    }
    let mut src = std::mem::take(keys);
    let mut dst = vec![0u64; n];
    for (d, h) in hist.iter().enumerate() {
        if h.contains(&n) {
            continue; // every key has the same byte here
        }
        let mut at = [0usize; 256];
        let mut sum = 0;
        for (slot, &count) in at.iter_mut().zip(h.iter()) {
            *slot = sum;
            sum += count;
        }
        for &k in &src {
            let b = ((k >> (d * 8)) & 0xff) as usize;
            dst[at[b]] = k;
            at[b] += 1;
        }
        std::mem::swap(&mut src, &mut dst);
    }
    *keys = src;
}

/// Whether a list of `ids` ids is none that a store keeps, however long it takes
/// to make: every query that wants it reads it again.
fn too_short_to_keep(ids: u32) -> bool {
    (ids as usize) < LIST_CACHE_MIN_LEN
}

/// An entry of a POS leaf, whose key is `(p, o, s)`.
type PosEntry = KeyEntry;

fn object_of(entry: &PosEntry) -> u32 {
    #[cfg(test)]
    tests::OBJECTS_READ.with(|n| n.set(n.get() + 1));
    id_at(entry, 6)
}

fn subject_of(entry: &PosEntry) -> u32 {
    id_at(entry, 10)
}

/// From so many triples an object on, on average, a pass over a predicate's
/// leaves looks for the end of each object's by growing steps, not at every
/// triple. (Measured, with runs of random length: at 16 the one takes as long as
/// the other, at 32 half as long, at 256 a fifth.)
const LONG_RUN: u64 = 32;

/// Hand the runs of entries with the same object in `entries`, which ascend, to
/// `f`: the first entry of each, and how many it has. A long one may come in
/// several pieces. Where they are `long`, or there is one only, a few entries of
/// each are looked at. An odd one among those looked at is an error
/// ([`check_entries`]).
fn for_each_object_run(
    entries: &[PosEntry],
    long: bool,
    mut f: impl FnMut(&PosEntry, usize),
) -> Result<()> {
    /// More entries than a leaf holds.
    const PIECE: usize = 256;
    let object = |e: Option<&PosEntry>| e.map(object_of);
    if long || object(entries.first()) == object(entries.last()) {
        let mut rest = entries;
        while let Some(first) = rest.first() {
            let n = object_run(rest)?;
            f(first, n);
            rest = &rest[n..];
        }
        return Ok(());
    }
    check_entries(entries)?;
    for piece in entries.chunks(PIECE) {
        // Where runs begin. No branch depends on it: many objects have one
        // triple, or two, and which is as good as chance.
        let (mut begins, mut runs) = ([0u8; PIECE], 1);
        for (i, two) in piece.windows(2).enumerate() {
            begins[runs % PIECE] = i as u8 + 1;
            runs += usize::from(object_of(&two[0]) != object_of(&two[1]));
        }
        for i in 0..runs {
            let from = usize::from(begins[i]);
            let to = match i + 1 < runs {
                true => usize::from(begins[i + 1]),
                false => piece.len(),
            };
            f(&piece[from], to - from);
        }
    }
    Ok(())
}

/// How many of `entries`, which ascend and are not none, have the object of the
/// first: found by steps that double and a binary search. An error if one of
/// those looked at is odd ([`check_entries`]).
fn object_run(entries: &[PosEntry]) -> Result<usize> {
    let object = object_of(&entries[0]);
    let mut looked = check_entries(slice::from_ref(&entries[0]));
    let mut same = |e: &PosEntry| {
        if looked.is_ok() {
            looked = check_entries(slice::from_ref(e));
        }
        object_of(e) == object
    };
    let (mut last, mut step) = (0, 1);
    while entries.get(last + step).is_some_and(&mut same) {
        last += step;
        step *= 2;
    }
    let end = entries.len().min(last + step);
    let n = last + 1 + entries[last + 1..end].partition_point(&mut same);
    looked.map(|()| n)
}

/// Ids met in any order and any number of times, to be had in order and each
/// once.
struct SeenIds {
    /// A bit for each id below the bound that was given.
    bits: Vec<u64>,
    /// The other ids.
    others: Vec<u64>,
}

impl SeenIds {
    /// None yet, of `ids` to come, repeated ones counted, of which few or none
    /// are not below `bound`.
    ///
    /// The bits take no more room than a list of the ids would, of eight bytes
    /// each; where they would, that list is made.
    fn new(ids: u32, bound: u32) -> SeenIds {
        let words = (bound as usize).div_ceil(64);
        let marks = words <= ids as usize;
        SeenIds {
            bits: vec![0; if marks { words } else { 0 }],
            others: with_hint(if marks && words > 0 { 0 } else { ids.into() }),
        }
    }

    #[inline]
    fn add(&mut self, id: u32) {
        match self.bits.get_mut(id as usize / 64) {
            Some(word) => *word |= 1 << (id % 64),
            None => self.others.push(id.into()),
        }
    }

    /// The ids, about `expect` different ones.
    fn into_sorted(self, expect: u32) -> Vec<u32> {
        let SeenIds { bits, mut others } = self;
        radix_sort_u64(&mut others);
        others.dedup();
        let mut ids: Vec<u32> = with_hint(expect.into());
        for (i, mut word) in bits.into_iter().enumerate() {
            while word != 0 {
                ids.push(i as u32 * 64 + word.trailing_zeros());
                word &= word - 1;
            }
        }
        // (All of them past the bits.)
        ids.extend(others.into_iter().map(|id| id as u32));
        ids
    }
}

/// `(a, b)` packed so that the packed order is the pair order.
#[inline]
fn pack(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

/// The pairs of packed keys sorted by [`radix_sort_u64`].
fn sorted_pairs(mut keys: Vec<u64>) -> Vec<(u32, u32)> {
    radix_sort_u64(&mut keys);
    keys.into_iter()
        .map(|k| ((k >> 32) as u32, k as u32))
        .collect()
}

fn with_hint<T>(hint: u64) -> Vec<T> {
    let mut v = Vec::new();
    if let Ok(n) = usize::try_from(hint) {
        let _ = v.try_reserve_exact(n);
    }
    v
}

/// The strings of `arr`'s keys `0..n`, by key (`None` for an empty slot), as an
/// in-memory dictionary keeps them. Bytes that are not UTF-8 are replaced.
fn load_slots(arr: &IvArray, pager: &Pager, n: u32) -> Result<Vec<Option<Arc<str>>>> {
    let mut out: Vec<Option<Arc<str>>> = with_hint(n.into());
    arr.for_each_range(pager, 0, n, |k, b| {
        out.resize(k as usize, None);
        out.push(Some(match std::str::from_utf8(b) {
            Ok(s) => Arc::from(s),
            Err(_) => Arc::from(String::from_utf8_lossy(b)),
        }));
        ControlFlow::Continue(())
    })?;
    Ok(out)
}

/// Decode a `(num, distinct_subj, distinct_obj)` stats record.
fn decode_pred_stat(rec: &[u8]) -> Option<PredStat> {
    if rec.len() < PRED_STAT_LEN {
        return None;
    }
    let u = |i: usize| u32::from_le_bytes([rec[i], rec[i + 1], rec[i + 2], rec[i + 3]]);
    Some((u(0), u(4), u(8)))
}

/// Write a predicate's `(num, distinct_subj, distinct_obj)` stats record. A
/// predicate whose triple count has fallen to zero is removed from the array
/// (its distinct counts are zero too), keeping the array sparse over live
/// predicates.
fn write_pred_stat(stats: &IvArray, pager: &mut Pager, pred: PredId, st: PredStat) -> Result<()> {
    let (num, dsub, dobj) = st;
    if num == 0 {
        stats.delete(pager, pred)?;
        return Ok(());
    }
    let mut rec = [0u8; PRED_STAT_LEN];
    rec[0..4].copy_from_slice(&num.to_le_bytes());
    rec[4..8].copy_from_slice(&dsub.to_le_bytes());
    rec[8..12].copy_from_slice(&dobj.to_le_bytes());
    stats.insert(pager, pred, &rec)
}

/// 12-byte composite key from three ids (big-endian, ordering-preserving).
pub(crate) fn key3(a: u32, b: u32, c: u32) -> [u8; 12] {
    let mut k = [0u8; 12];
    k[0..4].copy_from_slice(&be32(a));
    k[4..8].copy_from_slice(&be32(b));
    k[8..12].copy_from_slice(&be32(c));
    k
}

/// 16-byte quad key `g|s|p|o` (big-endian, ordering-preserving).
pub(crate) fn key4(g: u32, s: u32, p: u32, o: u32) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..4].copy_from_slice(&be32(g));
    k[4..16].copy_from_slice(&key3(s, p, o));
    k
}

/// 8-byte two-id prefix.
fn cat(a: u32, b: u32) -> [u8; 8] {
    let mut k = [0u8; 8];
    k[0..4].copy_from_slice(&be32(a));
    k[4..8].copy_from_slice(&be32(b));
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: &str = "\
<root> <name> \"Bookug Lobert\" .
<root> <contain> <node0> .
<root> <contain> <node1> .
<node1> <own> <point0> .
<node1> <own> <point1> .
";

    fn tmp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("gstore_disk_{tag}_{}.kv", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(Pager::wal_path(&p));
        p
    }

    /// Removes a test's files when dropped, also when it fails.
    struct Files(std::path::PathBuf);

    impl Drop for Files {
        fn drop(&mut self) {
            cleanup(&self.0);
        }
    }

    /// The subjects of a predicate, its objects and their counts are those of its
    /// pairs: with a few triples and with many, with one subject or object for
    /// all, with ids above those of the dictionary, through a cache that holds
    /// the predicate and through one that does not, before and after the store is
    /// written, and where the statistics are wrong.
    #[test]
    fn the_ids_of_a_predicate_are_those_of_its_pairs() {
        let path = tmp("ids_of_predicate");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 64).unwrap();
        let mut rng = Rng(23);
        // (Triples, different subjects, objects, the least object.)
        let shapes = [
            (0, 1, 1, 0),
            (1, 9, 9, 0),
            (40, 9000, 3, 0),
            (700, 1, 1 << 20, 7),
            (900, 1 << 20, 1, u32::MAX),
            (3000, 9000, 2000, 1 << 31),
            (20_000, 5000, 30, 0),
            (20_000, 9000, 15_000, u32::MAX - 20_000),
            (9_000, 1 << 31, 9_000, 0),
        ];
        let mut want = Vec::new();
        for (p, &(len, subjects, objects, least)) in shapes.iter().enumerate() {
            let mut pairs = std::collections::BTreeSet::new();
            for _ in 0..len {
                let pair = (least + rng.below(objects), rng.below(subjects));
                if pairs.insert(pair) {
                    st.insert_ids(IdTriple::new(pair.1, p as u32, pair.0))
                        .unwrap();
                }
            }
            want.push(pairs);
        }
        let check = |st: &DiskStore, what: &str| {
            for (p, pairs) in want.iter().enumerate() {
                let subjects: std::collections::BTreeSet<u32> =
                    pairs.iter().map(|&(_, s)| s).collect();
                let mut runs: Vec<ObjectRun> = Vec::new();
                for &(obj, sub) in pairs {
                    match runs.last_mut() {
                        Some(run) if run.obj == obj => run.count += 1,
                        _ => runs.push(ObjectRun {
                            obj,
                            count: 1,
                            first_sub: sub,
                        }),
                    }
                }
                let objects: Vec<u32> = runs.iter().map(|run| run.obj).collect();
                let p = p as u32;
                assert!(
                    st.try_subs_by_p(p).unwrap().iter().eq(&subjects),
                    "{what} {p}"
                );
                assert_eq!(st.try_objs_by_p(p).unwrap(), objects, "{what} {p}");
                let counts = st.try_object_counts(p).unwrap();
                assert!(counts.runs == runs && counts.first_subs, "{what} {p}");
            }
        };
        // How many entities there are decides how the subjects are sorted.
        for entities in [0, 5000, u32::MAX, 9000] {
            st.entity_count = entities;
            check(&st, &format!("{entities} entities"));
        }
        for wrong in [1, 5000, u32::MAX] {
            for stat in &mut st.stats {
                stat.0 = stat.0.wrapping_add(wrong);
            }
            check(&st, &format!("{wrong} too many"));
            for stat in &mut st.stats {
                stat.0 = stat.0.wrapping_sub(wrong);
            }
        }
        let stats = st.stats.clone();
        st.flush().unwrap();
        drop(st);
        for pages in [16, 1000] {
            let mut st = DiskStore::open(&path, pages).unwrap();
            check(&st, &format!("a cache of {pages} pages, no statistics"));
            // (Read at the open for the predicates of the dictionary: there is
            // none.)
            (st.stats, st.entity_count) = (stats.clone(), 9000);
            check(&st, &format!("a cache of {pages} pages"));
            check(&st, &format!("a cache of {pages} pages, again"));
        }
    }

    /// The ids of a predicate that is long for the cache are read past it: what
    /// was in the cache is still there. The pages of a short one are kept.
    #[test]
    fn long_lists_leave_the_cache_to_others() {
        let path = tmp("long_lists");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 4096).unwrap();
        // (A leaf has room for 255 keys.)
        let triples = (0..60_000).map(|i| IdTriple::new(i, 1, i * 7 % 50_000));
        let few = (0..500).map(|i| IdTriple::new(i, 2, i % 100));
        let few_ids = (0..60_000)
            .flat_map(|i| [IdTriple::new(i, 3, i % 1000), IdTriple::new(i % 1000, 4, i)]);
        for t in few.chain(triples).chain(few_ids) {
            st.insert_ids(t).unwrap();
        }
        let stats = st.stats.clone();
        st.flush().unwrap();
        drop(st);
        // The pages of the long one.
        let st = DiskStore::open(&path, 128).unwrap();
        let before = Pager::file_reads();
        io(scan_keys(&st.pos, &st.read_pager(), &be32(1), 12, |_| ())).unwrap();
        let all = Pager::file_reads() - before;
        assert!(all > 235);
        drop(st);
        let mut st = DiskStore::open(&path, 128).unwrap();
        // (Read at the open for the predicates of the dictionary: there is none.)
        (st.stats, st.entity_count) = (stats.clone(), 60_000);
        let reads = |f: &dyn Fn() -> usize, want: usize| {
            let before = Pager::file_reads();
            assert_eq!(f(), want);
            Pager::file_reads() - before
        };
        assert_eq!(reads(&|| st.try_subs_by_p(1).unwrap().len(), 60_000), all);
        let short = || st.try_subs_by_p(2).unwrap().len();
        assert!((2..12).contains(&reads(&short, 500)));
        assert_eq!(reads(&short, 500), 0);
        let long: [(&dyn Fn() -> usize, usize); 3] = [
            (&|| st.try_subs_by_p(1).unwrap().len(), 60_000),
            (&|| st.try_objs_by_p(1).unwrap().len(), 50_000),
            (&|| st.try_object_counts(1).unwrap().runs.len(), 50_000),
        ];
        for (f, want) in long {
            // (The path from the root and the first leaf are in the cache.)
            let read = reads(f, want);
            assert!((all - 4..=all).contains(&read), "{read} of {all} pages");
            assert_eq!(reads(&short, 500), 0);
        }
        // The pages of one that has few ids, too few for the list to be kept, if
        // they are no more than half of the cache.
        for pages in [128, 1500] {
            let mut st = DiskStore::open(&path, pages).unwrap();
            (st.stats, st.entity_count) = (stats.clone(), 60_000);
            let lists: [(&dyn Fn() -> usize, usize); 3] = [
                (&|| st.try_objs_by_p(3).unwrap().len(), 1000),
                (&|| st.try_subs_by_p(4).unwrap().len(), 1000),
                (&|| st.try_subs_by_p(1).unwrap().len(), 60_000),
            ];
            for (f, want) in lists {
                assert!(reads(f, want) > 235);
                let kept = pages == 1500 && want == 1000;
                assert_eq!(reads(f, want) == 0, kept, "{want} ids, {pages} pages");
            }
        }
    }

    thread_local! {
        /// How many entries' objects this thread has looked at.
        pub(super) static OBJECTS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// Of an object that has many triples a few are looked at to count them, not
    /// all: where most objects have many, and where a leaf holds those of one only.
    #[test]
    fn few_triples_of_an_object_are_looked_at() {
        let path = tmp("object_runs");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 1000).unwrap();
        for i in 0..20_000 {
            st.insert_ids(IdTriple::new(i, 1, i / 200)).unwrap();
            let object = if i < 14_000 { 7 } else { i };
            st.insert_ids(IdTriple::new(i, 2, object)).unwrap();
        }
        let looks = |p: u32, objects: usize| {
            let before = OBJECTS_READ.with(|n| n.get());
            assert_eq!(st.try_object_counts(p).unwrap().runs.len(), objects);
            assert_eq!(st.try_objs_by_p(p).unwrap().len(), objects);
            (OBJECTS_READ.with(|n| n.get()) - before) / 2
        };
        let (long, mixed) = (looks(1, 100), looks(2, 6001));
        assert!(long < 8_000, "{long}");
        assert!(mixed < 26_000, "{mixed}");
    }

    /// The pieces of the runs of entries with the same object, added up.
    #[test]
    fn object_runs_are_those_of_the_entries() {
        let mut rng = Rng(9);
        for round in 0..400 {
            let most = [1, 3, 40, 700][round % 4];
            let mut entries: Vec<PosEntry> = Vec::new();
            let mut object = rng.below(1 << 31);
            for _ in 0..rng.below(600) {
                if rng.below(most) == 0 {
                    object += 1 + rng.below(1 << 20);
                }
                let mut entry = [0; 16];
                entry[0] = 12;
                entry[6..10].copy_from_slice(&be32(object));
                entry[10..14].copy_from_slice(&be32(entries.len() as u32));
                entries.push(entry);
            }
            let mut want: Vec<(u32, usize)> = Vec::new();
            for e in &entries {
                match want.last_mut() {
                    Some((o, n)) if *o == object_of(e) => *n += 1,
                    _ => want.push((object_of(e), 1)),
                }
            }
            let (mut got, mut seen): (Vec<(u32, usize)>, _) = (Vec::new(), 0);
            let long = round / 4 % 2 == 0;
            for_each_object_run(&entries, long, |first, n| {
                assert_eq!(subject_of(first) as usize, seen);
                seen += n;
                match got.last_mut() {
                    Some((o, m)) if *o == object_of(first) => *m += n,
                    _ => got.push((object_of(first), n)),
                }
            })
            .unwrap();
            assert_eq!((got, seen), (want, entries.len()));
        }
    }

    /// An entry that is not of the index's shape is an error if it is looked at:
    /// anywhere where all are, else where the steps lead. Elsewhere it changes
    /// nothing.
    #[test]
    fn an_odd_entry_of_a_run_is_an_error() {
        let entry = |object: u32, subject: u32| {
            let mut entry: PosEntry = [0; 16];
            entry[0] = 12;
            entry[6..10].copy_from_slice(&be32(object));
            entry[10..14].copy_from_slice(&be32(subject));
            entry
        };
        // Runs of 5, 90 and 155 entries.
        let whole: Vec<PosEntry> = (0..250)
            .map(|i| entry(1 + u32::from(i >= 5) + u32::from(i >= 95), i))
            .collect();
        let runs = |entries: &[PosEntry], long: bool| {
            let mut runs = Vec::new();
            for_each_object_run(entries, long, |e, n| runs.push((object_of(e), n))).map(|()| runs)
        };
        let want = [(1, 5), (2, 90), (3, 155)];
        assert_eq!(runs(&whole, false).unwrap(), want);
        assert_eq!(runs(&whole, true).unwrap(), want);
        // Where the steps of each run lead, the last one of a run past its end.
        let steps = [
            [0, 1, 3, 7].as_slice(),
            &[5, 6, 8, 12, 20, 36, 68, 132],
            &[95, 96, 98, 102, 110, 126, 158, 222],
        ]
        .concat();
        for (at, odd) in (0..whole.len()).flat_map(|at| [(at, 0), (at, 14)]) {
            let mut entries = whole.clone();
            entries[at][odd] ^= 1;
            assert!(runs(&entries, false).is_err(), "{at} {odd}");
            if let Ok(got) = runs(&entries, true) {
                assert_eq!(got, want, "{at} {odd}");
                assert!(!steps.contains(&at), "{at} {odd} was looked at");
            }
        }
    }

    /// A predicate's list is all its pairs, by subject, then object: with fewer
    /// pairs than it takes for the list to be made and with more, with ids above
    /// those of the dictionary, and also where the statistics are wrong.
    #[test]
    fn a_long_list_is_all_pairs_of_the_predicate() {
        let path = tmp("made_list");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 32).unwrap();
        let mut rng = Rng(11);
        let lens = [0, 1, 600, MADE_MIN - 1, MADE_MIN, MADE_MIN + 1, 7000];
        let mut want = Vec::new();
        for (p, len) in lens.into_iter().enumerate() {
            let mut pairs = std::collections::BTreeSet::new();
            while pairs.len() < len {
                let above = if p % 2 == 0 { 0 } else { u32::MAX - 3000 };
                pairs.insert((above + rng.below(3000), rng.below(1 << 32)));
            }
            for &(s, o) in &pairs {
                st.insert_ids(IdTriple::new(s, p as u32, o)).unwrap();
            }
            want.push(pairs.into_iter().collect::<Vec<_>>());
        }
        for wrong in [0, 1, u32::MAX] {
            for (p, want) in want.iter().enumerate() {
                if let Some(stat) = st.stats.get_mut(p) {
                    stat.0 = stat.0.wrapping_add(wrong);
                }
                assert!(st.try_so_by_p(p as u32).unwrap() == *want, "{p}, {wrong}");
                if let Some(stat) = st.stats.get_mut(p) {
                    stat.0 = stat.0.wrapping_sub(wrong);
                }
            }
        }
    }

    /// A walk visits the pairs of a predicate's list, in its order: whole,
    /// up to a break, and up to wherever its budget ends — between two
    /// subjects, or within one that has many objects. What it says of the end
    /// is where the list goes on.
    #[test]
    fn walks_visit_the_pairs_of_the_list() {
        let path = tmp("walks");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 64).unwrap();
        let mut x = 7u64;
        let mut random = |n: u32| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u32 % n
        };
        let mut add = |s, p, o| st.insert_ids(IdTriple::new(s, p, o)).unwrap();
        // Predicates 1..=4: ever fewer subjects have them; 0 and 6 are below
        // and above on some of them, 5 is empty.
        for s in 0..3000 {
            for p in 0..5u32 {
                if random(1 << (2 * p)) == 0 {
                    for _ in 0..=random(3) {
                        add(s, p, random(500));
                    }
                }
            }
            if s % 11 == 0 {
                add(s, 6, s);
            }
        }
        // A subject whose run is read in pieces, the last subject there is,
        // and one that has nothing but predicate 7.
        for o in 0..2 * WALK_RUN as u32 + 10 {
            add(1500, 2, o + 1000);
        }
        add(u32::MAX, 3, 9);
        add(7, 7, 1);
        for p in 0..9 {
            let list = st.try_so_by_p(p).unwrap();
            let walk = |budget: u64, stop: Option<usize>| {
                let mut seen = Vec::new();
                let mut walk = Walk::within(budget);
                let end = st
                    .try_walk_so_by_p(p, &mut walk, &|| false, &mut |s, o| {
                        seen.push((s, o));
                        match stop {
                            Some(n) if seen.len() == n => ControlFlow::Break(()),
                            _ => ControlFlow::Continue(()),
                        }
                    })
                    .unwrap();
                (seen, end)
            };
            assert_eq!(walk(u64::MAX, None), (list.clone(), WalkEnd::Done));
            let n = list.len();
            for stop in [1, 2, 3, 50, n / 2, n]
                .into_iter()
                .filter(|k| (1..=n).contains(k))
            {
                let want = (list[..stop].to_vec(), WalkEnd::Stopped);
                assert_eq!(walk(u64::MAX, Some(stop)), want, "p{p} stopped at {stop}");
            }
            let mut inside = false;
            for budget in (0..1000).step_by(5).chain((1000..200_000).step_by(487)) {
                let (seen, end) = walk(budget, None);
                assert_eq!(seen, list[..seen.len()], "p{p}, budget {budget}");
                match end {
                    WalkEnd::Cut(last) => {
                        assert_eq!(last, seen.last().copied());
                        inside |=
                            last.is_some_and(|l| list.get(seen.len()).is_some_and(|x| x.0 == l.0));
                    }
                    end => assert_eq!((end, seen.len()), (WalkEnd::Done, n)),
                }
            }
            assert_eq!(inside, p == 2, "a run is only left within when it is long");
        }
    }

    /// A walk that finds nothing asks whether it was cancelled as often as
    /// one that does, and does not hold the pager then.
    #[test]
    fn a_walk_that_finds_nothing_can_be_cancelled() {
        let path = tmp("walk_cancel");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 256).unwrap();
        for s in 0..10_000 {
            st.insert_ids(IdTriple::new(s, 0, 1)).unwrap();
            st.insert_ids(IdTriple::new(s, 2, 1)).unwrap();
        }
        let asked = std::cell::Cell::new(0);
        let cancelled = |at: u32| {
            asked.set(0);
            let asked = &asked;
            let st = &st;
            move || {
                assert!(st.pager.try_write().is_ok());
                asked.set(asked.get() + 1);
                asked.get() == at
            }
        };
        let mut none = |_, _| panic!("nobody has it");
        let mut whole = Walk::within(u64::MAX);
        let end = st.try_walk_so_by_p(1, &mut whole, &cancelled(u32::MAX), &mut none);
        assert_eq!(end.unwrap(), WalkEnd::Done);
        assert!((9..=30).contains(&asked.get()), "{}", asked.get());
        let mut walk = Walk::within(u64::MAX);
        let end = st.try_walk_so_by_p(1, &mut walk, &cancelled(3), &mut none);
        assert_eq!((end.unwrap(), asked.get()), (WalkEnd::Stopped, 3));
        assert!(walk.spent < whole.spent / 2);
    }

    /// The subjects of a predicate start behind many others: a walk that
    /// cannot get there gives up soon, one that can finds out where, and
    /// from there on the first pair is at hand.
    #[test]
    fn a_walk_far_from_its_first_pair_gives_up_at_once() {
        let path = tmp("walk_far");
        let _files = Files(path.clone());
        let mut st = DiskStore::open(&path, 4096).unwrap();
        for s in 0..20_000 {
            st.insert_ids(IdTriple::new(s, 0, 1)).unwrap();
            if s >= 12_000 {
                // Few objects, and one for each subject.
                st.insert_ids(IdTriple::new(s, 1, s % 3)).unwrap();
                st.insert_ids(IdTriple::new(s, 2, 50_000 - s)).unwrap();
            }
        }
        for p in [1, 2] {
            let guess = st.first_subject_guess(p).unwrap();
            assert!((11_900..=16_000).contains(&guess), "p{p}: {guess}");
            let first = |walk: &mut Walk| {
                let mut seen = None;
                let end = st.try_walk_so_by_p(p, walk, &|| false, &mut |s, _| {
                    seen = Some(s);
                    ControlFlow::Break(())
                });
                (end.unwrap(), seen)
            };
            let mut there = Walk::within(u64::MAX);
            assert_eq!(first(&mut there), (WalkEnd::Stopped, Some(12_000)));
            assert_eq!(there.first, 12_000);
            let mut close = Walk::within(there.spent / 2);
            assert_eq!(first(&mut close), (WalkEnd::Cut(None), None));
            assert!(close.spent < there.spent / 40, "{close:?}, {there:?}");
            assert_eq!(close.first, 0);
            let mut again = Walk {
                first: there.first,
                ..Walk::within(1000)
            };
            assert_eq!(first(&mut again), (WalkEnd::Stopped, Some(12_000)));
        }
        // Subjects all over: no guess that would stop a walk.
        assert!(st.first_subject_guess(0).unwrap() < 10);
        assert_eq!(st.first_subject_guess(3).unwrap(), 0);
    }

    #[test]
    fn build_counts_match() {
        let path = tmp("counts");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        assert_eq!(ds.triple_count(), 5);
        assert_eq!(ds.entity_num(), 5); // root, node0, node1, point0, point1
        assert_eq!(ds.literal_num(), 1);
        assert_eq!(ds.predicate_num(), 3);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn access_patterns_against_memory() {
        // The disk store must answer every access pattern identically to the
        // in-memory store built from the same data.
        let path = tmp("patterns");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let (dict, mem) = ds.to_memory().unwrap();

        let root = dict.entity_id(&Term::iri("root").dict_key()).unwrap();
        let contain = dict.predicate_id(&Term::iri("contain").dict_key()).unwrap();

        // s p ?
        let mut disk = ds.o_by_sp(root, contain).unwrap();
        disk.sort_unstable();
        let mut memv = mem.o_by_sp(root, contain);
        memv.sort_unstable();
        assert_eq!(disk, memv);

        // s ? ?
        let mut dp = ds.po_by_s(root).unwrap();
        dp.sort_unstable();
        let mut mp = mem.po_by_s(root).to_vec();
        mp.sort_unstable();
        assert_eq!(dp, mp);

        // exists
        let node0 = dict.entity_id(&Term::iri("node0").dict_key()).unwrap();
        assert!(ds.exists(root, contain, node0).unwrap());
        assert!(!ds.exists(node0, contain, root).unwrap());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn persists_and_reopens() {
        let path = tmp("reopen");
        {
            let _ = DiskStore::build_str(&path, 64, SMALL).unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.triple_count(), 5);
        // A query-shaped lookup works after reopen.
        let (dict, _mem) = ds.to_memory().unwrap();
        let node1 = dict.entity_id(&Term::iri("node1").dict_key()).unwrap();
        let own = dict.predicate_id(&Term::iri("own").dict_key()).unwrap();
        assert_eq!(ds.o_by_sp(node1, own).unwrap().len(), 2);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn iter_all_roundtrips() {
        let path = tmp("iter");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        assert_eq!(ds.iter_all().unwrap().len(), 5);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_triple_updates_all_indexes() {
        let path = tmp("del_triple");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let t = Triple::new(Term::iri("node1"), Term::iri("own"), Term::iri("point0"));
        assert!(ds.delete_triple(&t).unwrap());
        assert_eq!(ds.triple_count(), 4);
        // deleting again is a no-op
        assert!(!ds.delete_triple(&t).unwrap());

        // the triple is gone from every access pattern
        let node1 = {
            let (dict, _) = ds.to_memory().unwrap();
            dict.entity_id(&Term::iri("node1").dict_key()).unwrap()
        };
        let own = ds
            .predicate_id(&Term::iri("own").dict_key())
            .unwrap()
            .unwrap();
        let point0 = {
            let (dict, _) = ds.to_memory().unwrap();
            dict.entity_id(&Term::iri("point0").dict_key()).unwrap()
        };
        assert!(!ds.exists(node1, own, point0).unwrap());
        let objs = ds.o_by_sp(node1, own).unwrap();
        assert_eq!(objs.len(), 1, "only point1 remains under (node1, own)");
        assert!(!objs.contains(&point0));
        assert!(!ds.s_by_po(own, point0).unwrap().contains(&node1));
        assert!(!ds.p_by_so(node1, point0).unwrap().contains(&own));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_then_reopen_persists() {
        let path = tmp("del_reopen");
        {
            let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
            let t = Triple::new(Term::iri("root"), Term::iri("contain"), Term::iri("node0"));
            assert!(ds.delete_triple(&t).unwrap());
            ds.flush().unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.triple_count(), 4);
        assert_eq!(ds.iter_all().unwrap().len(), 4);
        std::fs::remove_file(&path).ok();
    }

    // ---- key-level writes, named-graph quads, VS-tree staleness ------------

    #[test]
    fn key_level_writes_persist_with_their_terms() {
        let path = tmp("keys");
        {
            let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
            assert!(ds
                .insert_keys("<new>", "<rel>", "\"lit\"@en", true)
                .unwrap());
            assert!(
                !ds.insert_keys("<new>", "<rel>", "\"lit\"@en", true)
                    .unwrap(),
                "dup"
            );
            assert!(ds
                .delete_keys("<root>", "<contain>", "<node0>", false)
                .unwrap());
            // Unknown terms and wrong id spaces are simply absent.
            assert!(!ds
                .delete_keys("<ghost>", "<contain>", "<node0>", false)
                .unwrap());
            assert!(!ds
                .delete_keys("<new>", "<rel>", "\"lit\"@en", false)
                .unwrap());
            ds.flush().unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.triple_count(), 5);
        let (dict, mem) = ds.to_memory().unwrap();
        let s = dict.entity_id("<new>").unwrap();
        let p = dict.predicate_id("<rel>").unwrap();
        let o = dict.literal_id("\"lit\"@en").unwrap();
        assert!(mem.exists(s, p, o));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn named_graph_quads_persist_and_reload() {
        let path = tmp("quads");
        {
            let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
            assert!(ds
                .insert_quad_keys("<g1>", "<a>", "<p>", "<b>", false)
                .unwrap());
            assert!(ds
                .insert_quad_keys("<g1>", "<a>", "<p>", "\"x\"", true)
                .unwrap());
            assert!(ds
                .insert_quad_keys("<g2>", "<root>", "<contain>", "<node0>", false)
                .unwrap());
            assert!(
                !ds.insert_quad_keys("<g1>", "<a>", "<p>", "<b>", false)
                    .unwrap(),
                "dup"
            );
            assert!(ds
                .delete_quad_keys("<g1>", "<a>", "<p>", "\"x\"", true)
                .unwrap());
            assert!(!ds
                .delete_quad_keys("<g9>", "<a>", "<p>", "<b>", false)
                .unwrap());
            ds.flush().unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.quad_count(), 2);
        // Quads never touch the default graph.
        assert_eq!(ds.triple_count(), 5);
        let (dict, _) = ds.to_memory().unwrap();
        let named = ds.named_to_memory().unwrap();
        assert_eq!(named.len(), 2);
        let g1 = dict.entity_id("<g1>").unwrap();
        let (a, p, b) = (
            dict.entity_id("<a>").unwrap(),
            dict.predicate_id("<p>").unwrap(),
            dict.entity_id("<b>").unwrap(),
        );
        assert!(named[&g1].exists(a, p, b));
        assert_eq!(named[&g1].triple_count(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn vstree_staleness_flag_tracks_default_graph_writes() {
        let path = tmp("stale_flag");
        {
            let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
            assert!(ds.vstree_stale(), "a build's inserts mark it stale");
            ds.mark_vstree_fresh();
            ds.flush().unwrap();
        }
        {
            let mut ds = DiskStore::open(&path, 64).unwrap();
            assert!(!ds.vstree_stale(), "fresh persists");
            // A named-graph write does not affect the default-graph index …
            ds.insert_quad_keys("<g>", "<a>", "<p>", "<b>", false)
                .unwrap();
            assert!(!ds.vstree_stale());
            // … a default-graph delete does, and the flag is committed with it.
            ds.delete_keys("<node1>", "<own>", "<point0>", false)
                .unwrap();
            assert!(ds.vstree_stale());
            ds.flush().unwrap();
        }
        assert!(DiskStore::open(&path, 64).unwrap().vstree_stale());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn build_files_dispatches_on_extension() {
        // Review disk#13: unique to the process (the fixed name was removed
        // and rewritten under each other by concurrent test processes).
        let dir =
            std::env::temp_dir().join(format!("gstore_disk_formats_ut_{}", std::process::id()));
        /// Removes the directory also when an assertion fails (round-5
        /// review follow-up: it was removed only on the success path).
        struct Rm(std::path::PathBuf);
        impl Drop for Rm {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _rm = Rm(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let ttl = dir.join("d.ttl");
        std::fs::write(
            &ttl,
            "@prefix ex: <http://ex/> .\nex:a ex:p ex:b , ex:c .\n",
        )
        .unwrap();
        let nq = dir.join("d.nq");
        std::fs::write(
            &nq,
            "<http://ex/d> <http://ex/p> <http://ex/e> <http://ex/g> .\n",
        )
        .unwrap();
        let ds = DiskStore::build_files(dir.join("kv"), 64, &[&ttl, &nq]).unwrap();
        // The N-Quads statement keeps its graph: two default-graph triples and
        // one named-graph quad (no longer flattened into the default graph).
        assert_eq!(ds.triple_count(), 2);
        assert_eq!(ds.quad_count(), 1);
        let quads = ds.quads().unwrap();
        let g = ds.id_to_string(quads[0].0).unwrap();
        assert_eq!(g.as_deref(), Some("<http://ex/g>"));
    }

    // ---- out-of-core dictionary (lazy str↔id resolution) ------------------

    #[test]
    fn lazy_dictionary_resolves_term_and_id_on_demand() {
        let path = tmp("lazy_dict_direct");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let dict = ds.lazy_dictionary();
        assert!(dict.is_disk_backed());

        // term → id goes straight to the B+tree and caches no string.
        let node1 = dict.entity_id(&Term::iri("node1").dict_key()).unwrap();
        let own = dict.predicate_id(&Term::iri("own").dict_key()).unwrap();
        assert_eq!(
            ds.resident_string_count(),
            0,
            "term→id must not materialize"
        );

        // id → str materializes exactly the looked-up strings.
        assert_eq!(dict.term(node1).as_deref(), Some("<node1>"));
        assert_eq!(dict.pred(own).as_deref(), Some("<own>"));
        assert_eq!(ds.resident_string_count(), 2);

        // Re-resolving an already-seen id is free (no extra residency).
        assert_eq!(dict.term(node1).as_deref(), Some("<node1>"));
        assert_eq!(ds.resident_string_count(), 2);

        // The legacy `&str` forms are for in-memory dictionaries: here they
        // fail closed (contract C4), `None` plus a read error, and read nothing.
        let scope = crate::store::read_scope::ReadScope::enter();
        assert_eq!(dict.id_to_string(node1), None);
        assert_eq!(dict.predicate_to_string(own), None);
        assert_eq!(scope.error_count(), 2);
        drop(scope);
        assert_eq!(ds.resident_string_count(), 2);

        // Unknown terms/ids resolve to None without panicking.
        assert_eq!(dict.entity_id(&Term::iri("ghost").dict_key()), None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn lazy_query_does_not_load_whole_dictionary() {
        // A query over a disk store must answer correctly while keeping only the
        // terms it actually touches resident — not the full dictionary.
        let path = tmp("lazy_ooc");
        let n = 300u32;
        let mut content = String::new();
        for i in 0..n {
            content.push_str(&format!(
                "<http://ex/s{i}> <http://ex/p> <http://ex/o{i}> .\n"
            ));
        }
        let ds = DiskStore::build_str(&path, 64, &content).unwrap();
        // s0..s(n-1) and o0..o(n-1) are distinct entities; p is a predicate.
        assert_eq!(ds.entity_num(), 2 * n as usize);
        assert_eq!(
            ds.resident_string_count(),
            0,
            "nothing resident before a query"
        );

        let res = ds
            .query("SELECT ?o WHERE { <http://ex/s5> <http://ex/p> ?o }")
            .unwrap();
        match res {
            QueryResult::Select(rs) => {
                assert_eq!(rs.row_count(), 1);
                assert_eq!(rs.rows[0][0].as_deref(), Some("<http://ex/o5>"));
            }
            other => panic!("expected SELECT, got {other:?}"),
        }

        // Only the projected object's string was materialized — a tiny fraction
        // of the 600-entity dictionary.
        let resident = ds.resident_string_count();
        assert!(resident >= 1, "the result row must materialize its string");
        assert!(
            resident <= 4,
            "out-of-core: only looked-up keys resident, got {resident} of {}",
            ds.entity_num()
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn lazy_query_matches_eager_results() {
        // The lazy (out-of-core) dictionary path must produce the same answers as
        // resolving against a fully-materialized in-memory dictionary.
        let path = tmp("lazy_vs_eager");
        let n = 50u32;
        let mut content = String::new();
        for i in 0..n {
            content.push_str(&format!(
                "<http://ex/s{i}> <http://ex/p> <http://ex/o{i}> .\n"
            ));
        }
        let ds = DiskStore::build_str(&path, 64, &content).unwrap();
        let sparql = "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }";

        // Lazy path (DiskStore::query, on-demand dictionary).
        let lazy = match ds.query(sparql).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        // Eager path (full in-memory dictionary + store).
        let (dict, mem) = ds.to_memory().unwrap();
        let q = sparql::parse(sparql).unwrap();
        let eager = match Evaluator::new(&dict, &mem).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };

        let norm = |rs: &crate::query::ResultSet| {
            let mut v: Vec<Vec<Option<String>>> = rs.rows.clone();
            v.sort();
            v
        };
        assert_eq!(lazy.vars, eager.vars);
        assert_eq!(norm(&lazy), norm(&eager));
        assert_eq!(lazy.row_count(), n as usize);
        std::fs::remove_file(&path).ok();
    }

    // ---- VList-compressed value index (task 2) ----------------------------

    /// Build a hub subject with `n` objects under one predicate (object ids end
    /// up consecutive, so the VList compresses to ~1 byte/id).
    fn hub_store(path: &std::path::Path, n: u32) -> DiskStore {
        let mut content = String::new();
        for i in 0..n {
            content.push_str(&format!(
                "<http://ex/hub> <http://ex/p> <http://ex/o{i}> .\n"
            ));
        }
        DiskStore::build_str(path, 64, &content).unwrap()
    }

    #[test]
    fn compact_preserves_o_by_sp_and_compresses() {
        let path = tmp("vlist_compress");
        let n = 500u32;
        let mut ds = hub_store(&path, n);
        let hub = ds.term_id(&Term::iri("http://ex/hub")).unwrap().unwrap();
        let p = ds
            .predicate_id(&Term::iri("http://ex/p").dict_key())
            .unwrap()
            .unwrap();

        // Result before compaction (authoritative SPO scan).
        let before = ds.o_by_sp(hub, p).unwrap();
        assert_eq!(before.len(), n as usize);
        assert!(!ds.is_compacted());
        assert_eq!(ds.compact_value_len(hub, p).unwrap(), None);

        ds.compact().unwrap();
        assert!(ds.is_compacted());

        // Same objects, now served from the VList index.
        let after = ds.o_by_sp(hub, p).unwrap();
        assert_eq!(after, before);

        // The encoded value is far smaller than a raw 4-byte-per-id array.
        let raw = n as usize * 4;
        let enc = ds.compact_value_len(hub, p).unwrap().unwrap();
        assert!(
            enc < raw / 3,
            "VList value should be <1/3 of raw {raw} bytes, got {enc}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn query_correct_after_compact() {
        let path = tmp("vlist_query");
        let mut ds = hub_store(&path, 30);
        ds.compact().unwrap();
        ds.flush().unwrap();
        // The query path uses o_by_sp, now backed by the VList index.
        let res = ds
            .query("SELECT ?o WHERE { <http://ex/hub> <http://ex/p> ?o }")
            .unwrap();
        match res {
            QueryResult::Select(rs) => assert_eq!(rs.row_count(), 30),
            other => panic!("expected SELECT, got {other:?}"),
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn write_after_compact_invalidates_index() {
        let path = tmp("vlist_invalidate");
        let mut ds = hub_store(&path, 20);
        ds.compact().unwrap();
        assert!(ds.is_compacted());

        // A new triple must clear the flag and still read correctly (via scan).
        let t = Triple::new(
            Term::iri("http://ex/hub"),
            Term::iri("http://ex/p"),
            Term::iri("http://ex/extra"),
        );
        assert!(ds.insert_triple(&t).unwrap());
        assert!(!ds.is_compacted(), "write must invalidate the VList index");

        let hub = ds.term_id(&Term::iri("http://ex/hub")).unwrap().unwrap();
        let p = ds
            .predicate_id(&Term::iri("http://ex/p").dict_key())
            .unwrap()
            .unwrap();
        assert_eq!(ds.o_by_sp(hub, p).unwrap().len(), 21);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn compact_persists_across_reopen() {
        let path = tmp("vlist_reopen");
        let (hub, p);
        {
            let mut ds = hub_store(&path, 40);
            ds.compact().unwrap();
            ds.flush().unwrap();
            hub = ds.term_id(&Term::iri("http://ex/hub")).unwrap().unwrap();
            p = ds
                .predicate_id(&Term::iri("http://ex/p").dict_key())
                .unwrap()
                .unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert!(ds.is_compacted(), "compacted flag survives reopen");
        assert!(ds.compact_value_len(hub, p).unwrap().is_some());
        assert_eq!(ds.o_by_sp(hub, p).unwrap().len(), 40);
        std::fs::remove_file(&path).ok();
    }

    // ---- VList overflow chains (task 1) -----------------------------------

    #[test]
    fn compact_overflow_large_list_roundtrips() {
        // A single (sub, pred) with thousands of objects: the encoded VList far
        // exceeds an inline B+tree value, so it must spill into an overflow chain
        // and still read back exactly — gStore's VList large-block case.
        let path = tmp("vlist_overflow");
        let n = 6000u32;
        let mut ds = hub_store(&path, n);
        let hub = ds.term_id(&Term::iri("http://ex/hub")).unwrap().unwrap();
        let p = ds
            .predicate_id(&Term::iri("http://ex/p").dict_key())
            .unwrap()
            .unwrap();

        let before = ds.o_by_sp(hub, p).unwrap();
        assert_eq!(before.len(), n as usize);

        ds.compact().unwrap();
        assert!(ds.is_compacted());
        // The group is large enough to need an overflow chain spanning >1 page.
        assert_eq!(ds.compact_value_is_overflow(hub, p).unwrap(), Some(true));
        let logical = ds.compact_value_len(hub, p).unwrap().unwrap();
        assert!(
            logical > super::overflow::CHAIN_PAYLOAD,
            "encoded VList ({logical} B) should span multiple overflow pages"
        );

        // Same objects, now served from the overflow-backed VList index.
        let after = ds.o_by_sp(hub, p).unwrap();
        assert_eq!(after, before);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn overflow_query_correct_after_compact_and_reopen() {
        // End-to-end: a SPARQL query over an overflowed group must return every
        // object, both in-process after compaction and after a reopen.
        let path = tmp("vlist_overflow_query");
        let n = 5000u32;
        let (hub, p);
        {
            let mut ds = hub_store(&path, n);
            ds.compact().unwrap();
            ds.flush().unwrap();
            hub = ds.term_id(&Term::iri("http://ex/hub")).unwrap().unwrap();
            p = ds
                .predicate_id(&Term::iri("http://ex/p").dict_key())
                .unwrap()
                .unwrap();
            assert_eq!(ds.compact_value_is_overflow(hub, p).unwrap(), Some(true));
            let res = ds
                .query("SELECT ?o WHERE { <http://ex/hub> <http://ex/p> ?o }")
                .unwrap();
            match res {
                QueryResult::Select(rs) => assert_eq!(rs.row_count(), n as usize),
                other => panic!("expected SELECT, got {other:?}"),
            }
        }
        // Reopen: the overflow chain + head record persisted; reads still work.
        let ds = DiskStore::open(&path, 64).unwrap();
        assert!(ds.is_compacted());
        assert_eq!(ds.compact_value_is_overflow(hub, p).unwrap(), Some(true));
        assert_eq!(ds.o_by_sp(hub, p).unwrap().len(), n as usize);
        let res = ds
            .query("SELECT ?o WHERE { <http://ex/hub> <http://ex/p> ?o }")
            .unwrap();
        match res {
            QueryResult::Select(rs) => assert_eq!(rs.row_count(), n as usize),
            other => panic!("expected SELECT, got {other:?}"),
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn recompact_frees_overflow_chains_no_unbounded_growth() {
        // Rebuilding the index must free the previous overflow chain rather than
        // leaking its pages, so repeated compaction does not grow the file.
        let path = tmp("vlist_overflow_recompact");
        let mut ds = hub_store(&path, 6000);
        ds.compact().unwrap();
        ds.flush().unwrap();
        let pages_after_first = ds.page_count_for_test();
        for _ in 0..3 {
            ds.compact().unwrap();
        }
        ds.flush().unwrap();
        let pages_after_more = ds.page_count_for_test();
        assert!(
            pages_after_more <= pages_after_first,
            "recompaction leaked overflow pages: {pages_after_first} -> {pages_after_more}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn mixed_inline_and_overflow_groups_roundtrip() {
        // One small group (inline) and one huge group (overflow) in the same
        // store must both read back correctly after compaction.
        let path = tmp("vlist_mixed");
        let mut content = String::new();
        for i in 0..5u32 {
            content.push_str(&format!(
                "<http://ex/small> <http://ex/p> <http://ex/o{i}> .\n"
            ));
        }
        for i in 0..6000u32 {
            content.push_str(&format!(
                "<http://ex/big> <http://ex/p> <http://ex/b{i}> .\n"
            ));
        }
        let mut ds = DiskStore::build_str(&path, 64, &content).unwrap();
        let small = ds.term_id(&Term::iri("http://ex/small")).unwrap().unwrap();
        let big = ds.term_id(&Term::iri("http://ex/big")).unwrap().unwrap();
        let p = ds
            .predicate_id(&Term::iri("http://ex/p").dict_key())
            .unwrap()
            .unwrap();
        let small_before = ds.o_by_sp(small, p).unwrap();
        let big_before = ds.o_by_sp(big, p).unwrap();

        ds.compact().unwrap();
        assert_eq!(ds.compact_value_is_overflow(small, p).unwrap(), Some(false));
        assert_eq!(ds.compact_value_is_overflow(big, p).unwrap(), Some(true));
        assert_eq!(ds.o_by_sp(small, p).unwrap(), small_before);
        assert_eq!(ds.o_by_sp(big, p).unwrap(), big_before);
        std::fs::remove_file(&path).ok();
    }

    // ---- integer-keyed id arrays (IVArray, task 2) ------------------------

    #[test]
    fn ivarray_id_stores_match_memory_dictionary() {
        // The id→string stores now use the integer-keyed IvArray. Resolving ids
        // back to strings must be byte-identical to the in-memory dictionary
        // (rebuilt from the same disk store) for entities, literals, predicates.
        let path = tmp("ivarray_parity");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let (dict, _mem) = ds.to_memory().unwrap();
        for id in 0..ds.entity_num() as u32 {
            assert_eq!(
                ds.id_to_string(id).unwrap().as_deref(),
                dict.id_to_string(id),
                "entity id {id}"
            );
        }
        for i in 0..ds.literal_num() as u32 {
            let id = LITERAL_FIRST_ID + i;
            assert_eq!(
                ds.id_to_string(id).unwrap().as_deref(),
                dict.id_to_string(id),
                "literal id {id}"
            );
        }
        for p in 0..ds.predicate_num() as u32 {
            assert_eq!(
                ds.predicate_to_string(p).unwrap().as_deref(),
                dict.predicate_to_string(p),
                "predicate id {p}"
            );
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn ivarray_long_strings_roundtrip_through_disk_query() {
        // A long entity IRI (subject) and a long literal (object) — both far past
        // the IvArray inline capacity — must round-trip through the id→string
        // arrays' overflow chains, end to end via a SPARQL query.
        let path = tmp("ivarray_long");
        let long_iri = format!("http://ex/{}", "z".repeat(400));
        let long_lit = "x".repeat(500);
        let content = format!("<{long_iri}> <http://ex/p> \"{long_lit}\" .\n");
        let ds = DiskStore::build_str(&path, 64, &content).unwrap();

        // Direct id→string round-trip (entity + literal).
        let subj = ds.term_id(&Term::iri(&long_iri)).unwrap().unwrap();
        assert_eq!(
            ds.id_to_string(subj).unwrap().unwrap(),
            format!("<{long_iri}>")
        );

        // Full query path (uses the out-of-core DiskDict, also IvArray-backed).
        let res = ds
            .query("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
            .unwrap();
        match res {
            QueryResult::Select(rs) => {
                assert_eq!(rs.row_count(), 1);
                assert_eq!(
                    rs.rows[0][0].as_deref(),
                    Some(format!("<{long_iri}>").as_str())
                );
                assert_eq!(
                    rs.rows[0][1].as_deref(),
                    Some(format!("\"{long_lit}\"").as_str())
                );
            }
            other => panic!("expected SELECT, got {other:?}"),
        }
        std::fs::remove_file(&path).ok();
    }

    // ---- maintained degree / cardinality statistics -----------------------

    /// Authoritative (scan-based) recomputation of every statistic, to check the
    /// maintained counters against. Independent of the maintained state.
    fn scan_stats(ds: &DiskStore) -> (u32, u32, Vec<(u32, u32, u32)>) {
        let all = ds.iter_all().unwrap();
        let subs: std::collections::HashSet<u32> = all.iter().map(|t| t.sub).collect();
        let objs: std::collections::HashSet<u32> = all.iter().map(|t| t.obj).collect();
        let np = ds.predicate_num();
        let mut per_pred = Vec::with_capacity(np);
        for p in 0..np as u32 {
            let group: Vec<_> = all.iter().filter(|t| t.pred == p).collect();
            let num = group.len() as u32;
            let ds_: std::collections::HashSet<u32> = group.iter().map(|t| t.sub).collect();
            let do_: std::collections::HashSet<u32> = group.iter().map(|t| t.obj).collect();
            per_pred.push((num, ds_.len() as u32, do_.len() as u32));
        }
        (subs.len() as u32, objs.len() as u32, per_pred)
    }

    /// Assert the maintained statistics equal the authoritative scan.
    fn assert_stats_consistent(ds: &DiskStore) {
        let (subs, objs, per_pred) = scan_stats(ds);
        assert_eq!(
            ds.distinct_subject_count(),
            subs as usize,
            "distinct subjects"
        );
        assert_eq!(
            ds.distinct_object_count(),
            objs as usize,
            "distinct objects"
        );
        for (p, &(num, dsub, dobj)) in per_pred.iter().enumerate() {
            let p = p as u32;
            assert_eq!(ds.pred_num(p), num as usize, "pre2num({p})");
            assert_eq!(ds.pred_subject_count(p), dsub as usize, "pre2sub({p})");
            assert_eq!(ds.pred_object_count(p), dobj as usize, "pre2obj({p})");
            // TripleSource facade must agree with the inherent getters.
            assert_eq!(TripleSource::pred_card(ds, p), num as usize);
            assert_eq!(TripleSource::pred_distinct_subj(ds, p), dsub as usize);
            assert_eq!(TripleSource::pred_distinct_obj(ds, p), dobj as usize);
        }
    }

    #[test]
    fn maintained_stats_match_scan_after_build() {
        let path = tmp("stats_build");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        assert_stats_consistent(&ds);
        // Spot-check exact values for the known SMALL shape.
        // subjects: root, node1 → 2 distinct; contain has 2 objs (node0,node1).
        let contain = ds
            .predicate_id(&Term::iri("contain").dict_key())
            .unwrap()
            .unwrap();
        assert_eq!(ds.pred_num(contain), 2);
        assert_eq!(ds.pred_subject_count(contain), 1); // only <root>
        assert_eq!(ds.pred_object_count(contain), 2); // node0, node1
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn maintained_stats_track_inserts_and_deletes() {
        let path = tmp("stats_mutate");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        // Insert a fresh triple reusing an existing subject+predicate but a new obj.
        let t = Triple::new(Term::iri("root"), Term::iri("contain"), Term::iri("node9"));
        assert!(ds.insert_triple(&t).unwrap());
        assert_stats_consistent(&ds);
        // Re-inserting the same triple is a no-op and must not double-count.
        assert!(!ds.insert_triple(&t).unwrap());
        assert_stats_consistent(&ds);
        // Delete it again — the (contain,node9) object should drop out of pre2obj.
        assert!(ds.delete_triple(&t).unwrap());
        assert_stats_consistent(&ds);
        // Delete a whole predicate group down to nothing.
        for o in ["point0", "point1"] {
            let t = Triple::new(Term::iri("node1"), Term::iri("own"), Term::iri(o));
            assert!(ds.delete_triple(&t).unwrap());
        }
        assert_stats_consistent(&ds);
        let own = ds
            .predicate_id(&Term::iri("own").dict_key())
            .unwrap()
            .unwrap();
        assert_eq!(ds.pred_num(own), 0, "own group fully deleted");
        assert_eq!(ds.pred_subject_count(own), 0);
        assert_eq!(ds.pred_object_count(own), 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn maintained_stats_survive_random_churn() {
        // A deterministic pseudo-random insert/delete churn; the maintained stats
        // must equal the authoritative scan at every checkpoint.
        let path = tmp("stats_churn");
        let mut ds = DiskStore::open(&path, 128).unwrap();
        let mut state: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
        let mut seed: u64 = 0x1234_5678;
        let mut rng = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..400 {
            // Small id space so subjects/objects/preds recur (drives transitions).
            let s = (rng() % 8) as u32;
            let p = (rng() % 4) as u32;
            let o = (rng() % 8) as u32 + 100; // disjoint object id space
            let t = Triple::new(
                Term::iri(format!("s{s}")),
                Term::iri(format!("p{p}")),
                Term::iri(format!("o{o}")),
            );
            if rng() % 2 == 0 {
                ds.insert_triple(&t).unwrap();
                state.insert((s, p));
            } else {
                ds.delete_triple(&t).unwrap();
            }
            if step % 40 == 0 {
                assert_stats_consistent(&ds);
            }
        }
        assert_stats_consistent(&ds);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn maintained_stats_persist_across_reopen() {
        let path = tmp("stats_reopen");
        {
            let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
            ds.insert_triple(&Triple::new(
                Term::iri("root"),
                Term::iri("own"),
                Term::iri("pointX"),
            ))
            .unwrap();
            ds.flush().unwrap();
        }
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_stats_consistent(&ds);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rebuild_stats_is_idempotent_and_matches_scan() {
        let path = tmp("stats_rebuild");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let before_subj = ds.distinct_subject_count();
        let before_obj = ds.distinct_object_count();
        ds.rebuild_stats().unwrap();
        assert_eq!(ds.distinct_subject_count(), before_subj);
        assert_eq!(ds.distinct_object_count(), before_obj);
        assert_stats_consistent(&ds);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn degree_apis_match_access_patterns() {
        let path = tmp("degree");
        let ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let root = ds.term_id(&Term::iri("root")).unwrap().unwrap();
        let node1 = ds.term_id(&Term::iri("node1")).unwrap().unwrap();
        let point0 = ds.term_id(&Term::iri("point0")).unwrap().unwrap();
        let contain = ds
            .predicate_id(&Term::iri("contain").dict_key())
            .unwrap()
            .unwrap();
        let own = ds
            .predicate_id(&Term::iri("own").dict_key())
            .unwrap()
            .unwrap();

        // subject_degree = number of triples with that subject (out-degree).
        assert_eq!(
            ds.subject_degree(root).unwrap(),
            ds.po_by_s(root).unwrap().len()
        );
        assert_eq!(ds.subject_degree(root).unwrap(), 3); // name + contain*2
        assert_eq!(ds.subject_degree(node1).unwrap(), 2); // own*2
                                                          // object_degree = in-degree.
        assert_eq!(ds.object_degree(point0).unwrap(), 1);
        assert_eq!(ds.object_degree(root).unwrap(), 0); // root never an object
                                                        // getSubjectPredicateDegree / getObjectPredicateDegree.
        assert_eq!(
            ds.subject_predicate_degree(root, contain).unwrap(),
            ds.o_by_sp(root, contain).unwrap().len()
        );
        assert_eq!(ds.subject_predicate_degree(root, contain).unwrap(), 2);
        assert_eq!(ds.subject_predicate_degree(node1, own).unwrap(), 2);
        assert_eq!(
            ds.object_predicate_degree(point0, own).unwrap(),
            ds.s_by_po(own, point0).unwrap().len()
        );
        assert_eq!(ds.object_predicate_degree(point0, own).unwrap(), 1);
        // Absent combinations are zero, not errors.
        assert_eq!(ds.subject_predicate_degree(node1, contain).unwrap(), 0);
        std::fs::remove_file(&path).ok();
    }

    // ---- concurrent readers (task 4: RwLock latching) ---------------------

    #[test]
    fn concurrent_readers_get_consistent_results() {
        // `DiskStore` is `Send + Sync`, so an `Arc<DiskStore>` can be shared by
        // many threads that read concurrently through the pager's `RwLock` read
        // guard. Every thread must get correct query answers with no data race,
        // deadlock, or panic.
        use std::sync::Arc;
        use std::thread;

        // Compile-time proof that DiskStore is shareable across threads.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DiskStore>();

        let path = tmp("concurrent_readers");
        let n = 200u32;
        let mut content = String::new();
        for i in 0..n {
            content.push_str(&format!(
                "<http://ex/s{i}> <http://ex/p> <http://ex/o{i}> .\n"
            ));
        }
        let mut ds = DiskStore::build_str(&path, 64, &content).unwrap();
        ds.compact().unwrap();
        ds.flush().unwrap();
        let ds = Arc::new(ds);

        let mut handles = Vec::new();
        for t in 0..8usize {
            let ds = Arc::clone(&ds);
            handles.push(thread::spawn(move || {
                for round in 0..60usize {
                    let i = (t * 17 + round) % n as usize;
                    // Exercises term_id, o_by_sp (VList read), and id_to_string —
                    // all on the shared read path.
                    let res = ds
                        .query(&format!(
                            "SELECT ?o WHERE {{ <http://ex/s{i}> <http://ex/p> ?o }}"
                        ))
                        .unwrap();
                    match res {
                        QueryResult::Select(rs) => {
                            assert_eq!(rs.row_count(), 1);
                            assert_eq!(
                                rs.rows[0][0].as_deref(),
                                Some(format!("<http://ex/o{i}>").as_str())
                            );
                        }
                        other => panic!("expected SELECT, got {other:?}"),
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn id_spaces_are_bounded_like_the_dictionary() {
        use crate::dict::{ENTITY_ID_LIMIT, LITERAL_INDEX_LIMIT, PREDICATE_ID_LIMIT};
        let path = tmp("id_bounds");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        // Pretend each space is full: a *new* term must be refused (before
        // anything is written), while already-interned terms still resolve.
        ds.set_term_counts_for_test(
            Some(ENTITY_ID_LIMIT),
            Some(LITERAL_INDEX_LIMIT),
            Some(PREDICATE_ID_LIMIT),
        );
        let e = ds.intern_entity("<brand-new>").unwrap_err().to_string();
        assert!(e.contains("entity id space exhausted"), "{e}");
        let e = ds.intern_literal("\"brand-new\"").unwrap_err().to_string();
        assert!(e.contains("literal id space exhausted"), "{e}");
        let e = ds.intern_predicate("<brand-new>").unwrap_err().to_string();
        assert!(e.contains("predicate id space exhausted"), "{e}");
        assert!(ds.insert_keys("<root>", "<rel>", "<x>", false).is_err());
        assert_eq!(ds.intern_entity("<root>").unwrap(), 0);
        assert!(ds.intern_predicate("<contain>").is_ok());
        drop(ds);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(Pager::wal_path(&path)).ok();
    }

    // ---- Phase 6 R1-KV: contract-ordered try_* reads, exact counts --------

    fn cleanup(path: &std::path::Path) {
        std::fs::remove_file(path).ok();
        std::fs::remove_file(Pager::wal_path(path)).ok();
    }

    /// xorshift64*: deterministic data for the equivalence tests.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u32 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n) as u32
        }
    }

    #[test]
    fn radix_sort_equals_the_comparison_sort() {
        let mut rng = Rng(0x00C0_FFEE);
        for (n, spread) in [
            (0usize, 10u64),
            (5, 10),
            (511, 1 << 20),
            (512, 3),
            (3000, 1 << 20),
            (20_000, u64::from(u32::MAX)),
            (20_000, 1 << 31),
        ] {
            let mut keys: Vec<u64> = (0..n)
                .map(|_| {
                    let hi = u64::from(rng.below(spread));
                    // Literal-range ids set the top bit.
                    let lo = u64::from(rng.below(spread)) | (u64::from(rng.below(2)) << 31);
                    (hi << 32) | lo
                })
                .collect();
            let mut want = keys.clone();
            want.sort_unstable();
            radix_sort_u64(&mut keys);
            assert_eq!(keys, want, "n {n} spread {spread}");
            let pairs = sorted_pairs(want.clone());
            let mut tuples: Vec<(u32, u32)> =
                want.iter().map(|&k| ((k >> 32) as u32, k as u32)).collect();
            tuples.sort_unstable();
            assert_eq!(pairs, tuples);
        }
    }

    /// Build a disk store and an in-memory store holding the same id triples:
    /// `n` random inserts (entities, literals and a few predicates, interned
    /// through the store so ids are the store's), then every `del`-th triple
    /// deleted from both.
    fn twin_stores(
        path: &std::path::Path,
        seed: u64,
        n: usize,
        del: usize,
    ) -> (DiskStore, TripleStore) {
        let mut ds = DiskStore::open(path, 64).unwrap();
        let mut mem = TripleStore::new();
        let mut rng = Rng(seed);
        let mut added = Vec::new();
        for _ in 0..n {
            let s = ds.intern_entity(&format!("<s{}>", rng.below(60))).unwrap();
            let p = ds
                .intern_predicate(&format!("<p{}>", rng.below(7)))
                .unwrap();
            let o = if rng.below(3) == 0 {
                ds.intern_literal(&format!("\"l{}\"", rng.below(40)))
                    .unwrap()
            } else {
                // Objects overlap the subjects, so ids are both.
                ds.intern_entity(&format!("<s{}>", rng.below(90))).unwrap()
            };
            let t = IdTriple::new(s, p, o);
            assert_eq!(ds.insert_ids(t).unwrap(), mem.insert(t));
            added.push(t);
        }
        if del > 0 {
            for t in added.iter().step_by(del) {
                assert_eq!(ds.delete_ids(*t).unwrap(), mem.remove(*t));
            }
        }
        (ds, mem)
    }

    /// Every read of `ds` equals (in order) the same read of `mem`.
    fn assert_same_reads(ds: &DiskStore, mem: &TripleStore) {
        let ents: Vec<u32> = (0..ds.entity_num() as u32 + 2).collect();
        let lits: Vec<u32> = (0..ds.literal_num() as u32 + 2)
            .map(|i| LITERAL_FIRST_ID + i)
            .collect();
        let ids: Vec<u32> = ents.iter().chain(&lits).copied().collect();
        let preds: Vec<u32> = (0..ds.predicate_num() as u32 + 2).collect();
        let mem_src: &dyn TripleSource = mem;
        let disk_src: &dyn TripleSource = ds;
        for &s in &ents {
            assert_eq!(
                ds.try_po_by_s(s).unwrap(),
                mem.po_by_s(s).to_vec(),
                "po_by_s({s})"
            );
            assert_eq!(ds.count_po_by_s(s), mem.po_by_s(s).len() as u64);
            assert_eq!(disk_src.po_by_s(s), mem_src.po_by_s(s));
            let distinct_p = {
                let mut v: Vec<u32> = mem.po_by_s(s).iter().map(|x| x.0).collect();
                v.dedup();
                v.len() as u64
            };
            assert_eq!(ds.distinct_p_of_s(s), distinct_p);
            assert_eq!(ds.has_subject(s), !mem.po_by_s(s).is_empty());
            for &p in &preds {
                assert_eq!(
                    ds.try_o_by_sp(s, p).unwrap(),
                    mem.o_by_sp(s, p),
                    "o_by_sp({s},{p})"
                );
                assert_eq!(ds.count_o_by_sp(s, p), mem.o_by_sp(s, p).len() as u64);
            }
            for &o in &ids {
                assert_eq!(
                    ds.try_p_by_so(s, o).unwrap(),
                    mem.p_by_so(s, o),
                    "p_by_so({s},{o})"
                );
                assert_eq!(ds.count_p_by_so(s, o), mem.p_by_so(s, o).len() as u64);
                assert_eq!(ds.try_exists(s, 0, o).unwrap(), mem.exists(s, 0, o));
            }
        }
        for &o in &ids {
            assert_eq!(
                ds.try_ps_by_o(o).unwrap(),
                mem.ps_by_o(o).to_vec(),
                "ps_by_o({o})"
            );
            assert_eq!(ds.count_ps_by_o(o), mem.ps_by_o(o).len() as u64);
            assert_eq!(disk_src.ps_by_o(o), mem_src.ps_by_o(o));
            let mut ps: Vec<u32> = mem.ps_by_o(o).iter().map(|x| x.0).collect();
            ps.dedup();
            assert_eq!(ds.distinct_p_of_o(o), ps.len() as u64);
            assert_eq!(ds.has_object(o), !mem.ps_by_o(o).is_empty());
            for &p in &preds {
                assert_eq!(
                    ds.try_s_by_po(p, o).unwrap(),
                    mem.s_by_po(p, o),
                    "s_by_po({p},{o})"
                );
                assert_eq!(ds.count_s_by_po(p, o), mem.s_by_po(p, o).len() as u64);
            }
        }
        for &p in &preds {
            assert_eq!(
                ds.try_so_by_p(p).unwrap(),
                mem.so_by_p(p).to_vec(),
                "so_by_p({p})"
            );
            assert_eq!(ds.count_so_by_p(p), mem.so_by_p(p).len() as u64);
            assert_eq!(
                ds.try_subs_by_p(p).unwrap(),
                mem.subs_by_p(p),
                "subs_by_p({p})"
            );
            assert_eq!(
                ds.try_objs_by_p(p).unwrap(),
                mem.objs_by_p(p),
                "objs_by_p({p})"
            );
            assert_eq!(disk_src.so_by_p(p), mem_src.so_by_p(p));
            assert_eq!(ds.has_predicate(p), !mem.so_by_p(p).is_empty());
            assert_eq!(disk_src.pred_card(p), mem_src.pred_card(p));
            assert_eq!(
                disk_src.pred_distinct_subj(p),
                mem_src.pred_distinct_subj(p)
            );
            assert_eq!(disk_src.pred_distinct_obj(p), mem_src.pred_distinct_obj(p));
        }
        assert_eq!(
            ds.try_subject_keys().unwrap(),
            mem.subject_keys().collect::<Vec<_>>()
        );
        assert_eq!(
            ds.try_object_keys().unwrap(),
            mem.object_keys().collect::<Vec<_>>()
        );
        assert_eq!(
            ds.try_iter_all().unwrap(),
            mem.iter_all().collect::<Vec<_>>()
        );
        assert_eq!(disk_src.iter_all(), mem_src.iter_all());
        let mut spo: Vec<IdTriple> = mem.iter_all().collect();
        spo.sort_unstable_by_key(|t| (t.sub, t.pred, t.obj));
        assert_eq!(ds.try_iter_spo().unwrap(), spo);
        assert_eq!(disk_src.triple_count(), mem_src.triple_count());
        assert_eq!(disk_src.distinct_subjects(), mem_src.distinct_subjects());
        assert_eq!(disk_src.distinct_objects(), mem_src.distinct_objects());
        assert_eq!(disk_src.num_predicates(), mem_src.num_predicates());
        assert_eq!(ds.try_num_predicates().unwrap(), mem.num_predicates());
        assert_c1_overrides_match_defaults(disk_src, mem_src, &ents, &ids, &preds);
    }

    /// The C1 methods of `impl TripleSource for DiskStore` (which override the
    /// trait defaults with prefix counts) return exactly what the defaults
    /// compute over the list methods, and what the in-memory store answers.
    fn assert_c1_overrides_match_defaults(
        disk: &dyn TripleSource,
        mem: &dyn TripleSource,
        ents: &[u32],
        ids: &[u32],
        preds: &[u32],
    ) {
        let runs = |v: &[(u32, u32)]| crate::store::distinct_first(v);
        for &s in ents {
            assert_eq!(
                disk.count_po_by_s(s),
                disk.po_by_s(s).len() as u64,
                "count_po_by_s({s})"
            );
            assert_eq!(disk.count_po_by_s(s), mem.count_po_by_s(s));
            assert_eq!(
                disk.distinct_p_of_s(s),
                runs(&disk.po_by_s(s)),
                "distinct_p_of_s({s})"
            );
            assert_eq!(disk.distinct_p_of_s(s), mem.distinct_p_of_s(s));
            assert_eq!(
                disk.has_subject(s),
                !disk.po_by_s(s).is_empty(),
                "has_subject({s})"
            );
            assert_eq!(disk.has_subject(s), mem.has_subject(s));
            for &p in preds {
                assert_eq!(disk.count_o_by_sp(s, p), disk.o_by_sp(s, p).len() as u64);
                assert_eq!(disk.count_o_by_sp(s, p), mem.count_o_by_sp(s, p));
            }
            for &o in ids {
                assert_eq!(disk.count_p_by_so(s, o), disk.p_by_so(s, o).len() as u64);
                assert_eq!(disk.count_p_by_so(s, o), mem.count_p_by_so(s, o));
            }
        }
        for &o in ids {
            assert_eq!(
                disk.count_ps_by_o(o),
                disk.ps_by_o(o).len() as u64,
                "count_ps_by_o({o})"
            );
            assert_eq!(disk.count_ps_by_o(o), mem.count_ps_by_o(o));
            assert_eq!(
                disk.distinct_p_of_o(o),
                runs(&disk.ps_by_o(o)),
                "distinct_p_of_o({o})"
            );
            assert_eq!(disk.distinct_p_of_o(o), mem.distinct_p_of_o(o));
            assert_eq!(
                disk.has_object(o),
                !disk.ps_by_o(o).is_empty(),
                "has_object({o})"
            );
            assert_eq!(disk.has_object(o), mem.has_object(o));
            for &p in preds {
                assert_eq!(disk.count_s_by_po(p, o), disk.s_by_po(p, o).len() as u64);
                assert_eq!(disk.count_s_by_po(p, o), mem.count_s_by_po(p, o));
            }
        }
        for &p in preds {
            assert_eq!(
                disk.count_so_by_p(p),
                disk.so_by_p(p).len() as u64,
                "count_so_by_p({p})"
            );
            assert_eq!(disk.count_so_by_p(p), mem.count_so_by_p(p));
            assert_eq!(
                disk.has_predicate(p),
                !disk.so_by_p(p).is_empty(),
                "has_predicate({p})"
            );
            assert_eq!(disk.has_predicate(p), mem.has_predicate(p));
        }
    }

    #[test]
    fn try_reads_equal_triple_store_in_order() {
        for (seed, n, del) in [
            (1u64, 0usize, 0usize),
            (2, 1, 0),
            (3, 400, 0),
            (4, 900, 3),
            (5, 700, 1),
        ] {
            let path = tmp(&format!("twin_{seed}"));
            let (ds, mem) = twin_stores(&path, seed, n, del);
            assert_same_reads(&ds, &mem);
            // The same after a commit and a reopen (the stats mirror reloads).
            ds.commit().unwrap();
            drop(ds);
            let ds = DiskStore::open(&path, 64).unwrap();
            assert_same_reads(&ds, &mem);
            cleanup(&path);
        }
    }

    /// The objects of a predicate with few of them for its triples are found
    /// by searches, those of the others by a pass over its leaves: both give
    /// the list, whatever the lengths of the objects' runs.
    #[test]
    fn the_objects_of_a_predicate_are_searched_for_when_they_are_few() {
        let path = tmp("few_objects");
        let mut ds = DiskStore::open(&path, 256).unwrap();
        let id = |ds: &mut DiskStore, i: u32| ds.intern_entity(&format!("<e{i}>")).unwrap();
        let ids: Vec<u32> = (0..12_000).map(|i| id(&mut ds, i)).collect();
        for p in 0..3 {
            ds.intern_predicate(&format!("<p{p}>")).unwrap();
        }
        let mut triples = Vec::new();
        // p0 and p2: many objects. p1: one held by most subjects, several by
        // one or a few (neighbours in one leaf), one by a thousand.
        let hub = [ids[0], ids[5], ids[6], ids[7], ids[500], ids[11_999]];
        for (i, &s) in ids.iter().enumerate() {
            triples.push(IdTriple::new(s, 0, ids[(i * 7) % 6000]));
            triples.push(IdTriple::new(s, 1, hub[4]));
            triples.push(IdTriple::new(s, 2, s));
            if i < 1000 {
                triples.push(IdTriple::new(s, 1, hub[2]));
            }
        }
        for (i, &o) in hub.iter().enumerate() {
            triples.push(IdTriple::new(ids[i], 1, o));
        }
        let mut mem = TripleStore::new();
        mem.bulk_load(triples.iter().copied());
        for t in triples {
            ds.insert_ids(t).unwrap();
        }
        assert!(!ds.seeks_objects(0) && ds.seeks_objects(1) && !ds.seeks_objects(2));
        assert_eq!(ds.try_objs_by_p(1).unwrap(), hub);
        for p in 0..4 {
            let list = mem.objs_by_p(p);
            assert_eq!(ds.try_objs_by_p(p).unwrap(), list, "objs_by_p({p})");
            // Bounded: by the length of the list and by the work, which is
            // small for the searches.
            let cost = ds.objs_by_p_cost(p);
            let within = |max_ids, budget| ds.objs_by_p_within(p, max_ids, budget);
            assert_eq!(within(list.len(), cost), Some(list.clone()));
            if !list.is_empty() {
                assert_eq!(within(list.len() - 1, u64::MAX), None);
                assert_eq!(within(list.len(), cost - 1), None);
            }
        }
        assert_eq!(ds.objs_by_p_cost(1), 6 * 64);
        drop(ds);
        cleanup(&path);
    }

    /// The per-thread SPO leaf ([`SpoRun`]) answers point reads exactly as the
    /// tree does — in ascending, descending and scattered probe orders, across
    /// writes (each moves the version) and with a second store instance
    /// (a read-only view) probed on the same thread in between.
    #[test]
    fn spo_point_reads_through_the_cached_leaf_equal_the_tree() {
        let path = tmp("spo_run");
        let (mut ds, mut mem) = twin_stores(&path, 21, 3000, 4);
        let check = |ds: &DiskStore, mem: &TripleStore, order: &[u32]| {
            let preds: Vec<u32> = mem.predicates().collect();
            for &s in order {
                assert_eq!(ds.try_po_by_s(s).unwrap(), mem.po_by_s(s), "po_by_s {s}");
                for &p in &preds {
                    let objs = ds.try_o_by_sp(s, p).unwrap();
                    assert_eq!(objs, mem.o_by_sp(s, p), "o_by_sp {s} {p}");
                    for &o in objs.iter().take(2) {
                        assert!(ds.try_exists(s, p, o).unwrap());
                        assert!(!ds.try_exists(s, p, o.wrapping_add(1_000_000)).unwrap());
                    }
                }
            }
        };
        let mut subjects: Vec<u32> = mem.subject_keys().collect();
        subjects.push(4_000_000); // never a subject
        check(&ds, &mem, &subjects);
        let mut rev = subjects.clone();
        rev.reverse();
        check(&ds, &mem, &rev);
        let scattered: Vec<u32> = (0..subjects.len())
            .map(|i| subjects[(i * 7919) % subjects.len()])
            .collect();
        check(&ds, &mem, &scattered);
        // A view on the same thread, then writes through the store.
        let view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
        check(&view, &mem, &subjects[..50.min(subjects.len())]);
        drop(view);
        let s0 = subjects[0];
        let t = IdTriple::new(s0, 0, LITERAL_FIRST_ID);
        assert!(ds.insert_ids(t).unwrap());
        assert!(mem.insert(t));
        check(&ds, &mem, &subjects[..20.min(subjects.len())]);
        let first = mem.iter_all().next().unwrap();
        assert!(ds.delete_ids(first).unwrap());
        assert!(mem.remove(first));
        check(&ds, &mem, &subjects);
        drop(ds);
        cleanup(&path);
    }

    #[test]
    fn exact_counts_after_deleting_whole_predicates_and_subjects() {
        let path = tmp("exact_counts");
        let (mut ds, mut mem) = twin_stores(&path, 9, 500, 0);
        // Remove every triple of predicate 0 and of subject 0.
        let doomed: Vec<IdTriple> = mem
            .iter_all()
            .filter(|t| t.pred == 0 || t.sub == 0)
            .collect();
        for t in doomed {
            assert!(ds.delete_ids(t).unwrap());
            assert!(mem.remove(t));
        }
        assert_eq!(ds.distinct_subject_count(), mem.distinct_subjects());
        assert_eq!(TripleSource::num_predicates(&ds), mem.num_predicates());
        assert!(TripleSource::num_predicates(&ds) < ds.predicate_num());
        assert!(!ds.has_predicate(0) && !ds.has_subject(0));
        assert_same_reads(&ds, &mem);
        // Empty store: zero, not one.
        let path2 = tmp("exact_counts_empty");
        let empty = DiskStore::open(&path2, 16).unwrap();
        assert_eq!(TripleSource::distinct_subjects(&empty), 0);
        assert_eq!(TripleSource::num_predicates(&empty), 0);
        cleanup(&path);
        cleanup(&path2);
    }

    #[test]
    fn entity_adjacency_pass_matches_per_entity_reads() {
        let path = tmp("adjacency");
        let (ds, mem) = twin_stores(&path, 21, 800, 4);
        // The reference: what `vstree_entries` reads per entity.
        let mut ids: Vec<u32> = mem.subject_keys().collect();
        ids.extend(mem.object_keys().filter(|&o| !is_literal_id(o)));
        ids.sort_unstable();
        ids.dedup();
        let mut seen = Vec::new();
        ds.for_each_entity_adjacency(|e, out, inn| {
            assert_eq!(out, mem.po_by_s(e), "out edges of {e}");
            assert_eq!(inn, mem.ps_by_o(e), "in edges of {e}");
            seen.push(e);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(seen, ids);
        let mut n = 0;
        ds.for_each_entity_adjacency(|_, _, _| {
            n += 1;
            if n == 3 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert_eq!(n, 3);
        cleanup(&path);
    }

    #[test]
    fn a_failed_write_leaves_no_trace() {
        let path = tmp("atomic_fail");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let (ents, preds) = (ds.entity_num(), ds.predicate_num());
        let pages = ds.page_count_for_test();
        // The predicate space is full, so the insert fails *after* interning
        // its new subject: the whole operation is rolled back.
        ds.set_term_counts_for_test(None, None, Some(crate::dict::PREDICATE_ID_LIMIT));
        assert!(ds
            .insert_keys("<brand-new>", "<rel>", "<x>", false)
            .is_err());
        ds.set_term_counts_for_test(None, None, Some(preds as u32));
        assert_eq!(ds.entity_num(), ents, "the subject term was rolled back");
        assert_eq!(ds.term_id(&Term::iri("brand-new")).unwrap(), None);
        assert_eq!(ds.page_count_for_test(), pages);
        assert_eq!(ds.triple_count(), 5);
        // A key too large for a page fails the same way, after the subject.
        let huge = format!("<{}>", "z".repeat(PAGE_SIZE));
        assert!(ds
            .insert_keys("<brand-new>", "<rel>", &huge, false)
            .is_err());
        assert_eq!(ds.entity_num(), ents);
        // The store stays usable and consistent.
        assert!(ds
            .insert_keys("<brand-new>", "<rel>", "<x>", false)
            .unwrap());
        assert_eq!(ds.entity_num(), ents + 2);
        ds.flush().unwrap();
        drop(ds);
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.entity_num(), ents + 2);
        assert_eq!(ds.triple_count(), 6);
        let (dict, mem) = ds.to_memory().unwrap();
        assert_eq!(dict.entity_num(), ents + 2);
        assert_eq!(mem.triple_count(), 6);
        cleanup(&path);
    }

    #[test]
    fn large_terms_split_pages_by_bytes_and_keep_the_store_usable() {
        // Phase 6 R1 review: three small literals, then three of 1.4 KB, used
        // to split a literal2id leaf at its middle entry, past the page: a
        // panic that also poisoned the shared pager. Subjects of 2 KB did the
        // same in entity2id.
        let path = tmp("large_terms");
        let mut ds = DiskStore::open(&path, 64).unwrap();
        let mut lits: Vec<String> = ["\"a\"", "\"b\"", "\"c\""].map(String::from).to_vec();
        lits.extend((b'x'..=b'z').map(|c| format!("\"{}\"", (c as char).to_string().repeat(1400))));
        for (i, lit) in lits.iter().enumerate() {
            assert!(ds
                .insert_keys(&format!("<s{}>", i % 3), "<p>", lit, true)
                .unwrap());
        }
        let long = |c: char| {
            format!(
                "<{}>",
                c.to_string().repeat(super::super::bptree::MAX_KEY_LEN - 2)
            )
        };
        for s in ["<a>".to_string(), "<b>".to_string(), long('y'), long('z')] {
            assert!(ds.insert_keys(&s, "<q>", "<o>", false).unwrap());
        }
        // A key over the limit is refused cleanly, and nothing is poisoned.
        let too_long = format!("<{}>", "w".repeat(super::super::bptree::MAX_KEY_LEN));
        assert!(ds.insert_keys(&too_long, "<q>", "<o>", false).is_err());
        assert_eq!(ds.try_iter_spo().unwrap().len(), 10);
        ds.flush().unwrap();
        drop(ds);
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.triple_count(), 10);
        let (dict, mem) = ds.to_memory().unwrap();
        assert_eq!(mem.triple_count(), 10);
        for lit in &lits {
            assert!(dict.literal_id(lit).is_some(), "{} bytes", lit.len());
        }
        assert!(dict.entity_id(&long('z')).is_some());
        assert!(dict.entity_id(&too_long).is_none());
        cleanup(&path);
    }

    #[test]
    fn a_panicking_write_is_rolled_back_without_poisoning_the_pager() {
        let path = tmp("write_panic");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
        let (ents, pages) = (ds.entity_num(), ds.page_count_for_test());
        let r: Result<()> = ds.write_op(|st, pg| {
            st.intern_entity_in(pg, "<half-done>")?;
            panic!("a bug inside a write");
        });
        let err = r.unwrap_err().to_string();
        assert!(err.contains("a bug inside a write"), "{err}");
        assert_eq!(ds.entity_num(), ents);
        assert_eq!(ds.page_count_for_test(), pages);
        assert_eq!(ds.term_id(&Term::iri("half-done")).unwrap(), None);
        // Readers and writers sharing the pager carry on.
        assert_eq!(view.try_iter_spo().unwrap().len(), 5);
        assert!(ds
            .insert_keys("<after>", "<own>", "<point0>", false)
            .unwrap());
        assert_eq!(ds.try_iter_spo().unwrap().len(), 6);
        cleanup(&path);
    }

    #[test]
    fn a_logical_insert_is_one_commit_unit_even_with_a_tiny_cache() {
        // With an 8-page cache, a single insert touches more pages than fit;
        // the operation must still never be committed in part, so the file only
        // ever holds whole triples. We check that every commit point (flushes
        // forced by later operations) leaves the three indexes in agreement.
        let path = tmp("atomic_tiny_cache");
        let mut ds = DiskStore::open(&path, 8).unwrap();
        for i in 0..300u32 {
            ds.insert_keys(
                &format!("<http://ex/subject/with/a/long/iri/{i}>"),
                &format!("<http://ex/p{}>", i % 5),
                &format!("\"literal value number {i}\""),
                true,
            )
            .unwrap();
            if i % 37 == 0 {
                // Open the committed file alone: it must be self-consistent.
                let snap = DiskStore::open(&path, 64).unwrap();
                let spo = snap.try_iter_spo().unwrap();
                assert_eq!(spo.len() as u64, snap.triple_count());
                let mut pos = 0;
                for p in 0..snap.predicate_num() as u32 {
                    pos += snap.try_so_by_p(p).unwrap().len();
                }
                assert_eq!(pos, spo.len(), "POS agrees with SPO at a commit point");
                assert_eq!(
                    snap.try_object_keys().unwrap().len() as u64,
                    snap.triple_count()
                );
                let (dict, _) = snap.to_memory().unwrap();
                assert_eq!(dict.entity_num(), snap.entity_num());
            }
        }
        cleanup(&path);
    }

    #[test]
    fn read_only_view_shares_the_pager() {
        let path = tmp("view");
        let mut ds = DiskStore::build_str(&path, 64, SMALL).unwrap();
        let mut view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
        assert!(view.is_read_only());
        assert_eq!(view.triple_count(), 5);
        assert_eq!(view.try_iter_all().unwrap(), ds.try_iter_all().unwrap());
        assert_eq!(TripleSource::num_predicates(&view), 3);
        assert!(view.insert_keys("<a>", "<b>", "<c>", false).is_err());
        assert!(view.flush().is_err() && view.commit().is_err());
        // The writer goes on; the view's counters catch up on refresh, its
        // index reads see the shared pages at once.
        assert!(ds.insert_keys("<a>", "<b>", "<c>", false).unwrap());
        assert_eq!(view.triple_count(), 5);
        assert_eq!(view.try_iter_spo().unwrap().len(), 6);
        view.refresh().unwrap();
        assert_eq!(view.triple_count(), 6);
        assert_eq!(TripleSource::num_predicates(&view), 4);
        ds.commit().unwrap();
        cleanup(&path);
    }

    #[test]
    fn a_second_reader_reads_the_committed_file_through_its_own_cache() {
        let path = tmp("second_reader");
        let _files = Files(path.clone());
        let content = |ds: &DiskStore| {
            let (dict, store) = ds.to_memory().unwrap();
            let bytes = bincode::serialize(&dict).unwrap();
            (bytes, bincode::serialize(&store).unwrap())
        };
        let want = content(&DiskStore::build_str(&path, 64, SMALL).unwrap());
        let mut ds = DiskStore::open(&path, 64).unwrap();
        let cached = |ds: &DiskStore| ds.read_pager().cached_pages();
        let before = cached(&ds);
        let mut reader = ds.second_reader(&path).unwrap();
        // The statistics, a pass over all predicates, are not read again.
        assert_eq!(cached(&reader), 0);
        assert!(content(&reader) == want);
        assert_eq!(cached(&ds), before);
        assert!(cached(&reader) > before);
        assert!(reader.is_read_only());
        assert!(reader.insert_keys("<a>", "<b>", "<c>", false).is_err());
        drop(reader);
        // What is not in the file yet, no reader finds there.
        assert!(ds.insert_keys("<a>", "<b>", "<c>", false).unwrap());
        assert!(ds.second_reader(&path).is_none());
        ds.commit().unwrap();
        assert_eq!(ds.second_reader(&path).unwrap().triple_count(), 6);
        // Nor does it if the path names another file by now.
        let other = tmp("second_reader_other");
        let _other = Files(other.clone());
        drop(DiskStore::open(&other, 64).unwrap());
        assert!(ds.second_reader(&other).is_none());
        // No file is made where there is none.
        cleanup(&other);
        assert!(ds.second_reader(&other).is_none());
        assert!(!other.exists());
    }

    #[test]
    fn a_view_reads_the_vlist_index_only_while_it_is_current() {
        // Phase 6 R1 review: a view built after `compact` kept its own copy of
        // the compacted flag, so once the writer changed a group its `o_by_sp`
        // answered from the outdated VList while its other reads were live.
        let path = tmp("view_compacted");
        let mut ds =
            DiskStore::build_str(&path, 64, "<a> <p> <b> .\n<a> <p> <c> .\n<a> <q> <d> .\n")
                .unwrap();
        ds.compact().unwrap();
        let view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
        assert!(view.is_compacted());
        let a = ds.term_id(&Term::iri("a")).unwrap().unwrap();
        let p = ds.predicate_id("<p>").unwrap().unwrap();
        assert_eq!(
            view.try_o_by_sp(a, p).unwrap(),
            ds.try_o_by_sp(a, p).unwrap()
        );
        assert!(ds.insert_keys("<a>", "<p>", "<e>", false).unwrap());
        assert!(!view.is_compacted());
        let live = ds.try_o_by_sp(a, p).unwrap();
        assert_eq!(live.len(), 3);
        assert_eq!(view.try_o_by_sp(a, p).unwrap(), live);
        assert!(ds.delete_keys("<a>", "<p>", "<b>", false).unwrap());
        assert_eq!(
            view.try_o_by_sp(a, p).unwrap(),
            ds.try_o_by_sp(a, p).unwrap()
        );
        // Compacted again: the view uses the new index at once.
        ds.compact().unwrap();
        assert!(view.is_compacted());
        assert_eq!(
            view.try_o_by_sp(a, p).unwrap(),
            ds.try_o_by_sp(a, p).unwrap()
        );
        cleanup(&path);
    }

    /// A read-only view's per-thread SPO cursor (`SpoWalk`) holds a copy of
    /// its leaf: a write through the writer sharing the pager must make it
    /// start over — stepping the old copy answered without the writer's
    /// insert, and with its delete undone. (Every number of earlier reads,
    /// so that some read tries a step whatever the locality score says.)
    #[test]
    fn a_view_steps_no_leaf_copy_older_than_the_writers_writes() {
        let path = tmp("view_spo_walk");
        let mut ds = DiskStore::build_str(&path, 64, "<a> <p> <b> .\n<c> <p> <d> .\n").unwrap();
        let a = ds.term_id(&Term::iri("a")).unwrap().unwrap();
        let c = ds.term_id(&Term::iri("c")).unwrap().unwrap();
        let p = ds.predicate_id("<p>").unwrap().unwrap();
        for n in 0..=2 * SPO_WALK_RETRY + 1 {
            let o = format!("<e{n}>");
            let view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
            for _ in 0..n {
                view.try_po_by_s(a).unwrap();
            }
            assert!(ds.insert_keys("<c>", "<p>", &o, false).unwrap());
            assert_eq!(
                view.try_po_by_s(c).unwrap(),
                ds.try_po_by_s(c).unwrap(),
                "after {n} reads: the writer's insert is missing"
            );
            let view = DiskStore::from_shared_pager(ds.shared_pager()).unwrap();
            for _ in 0..n {
                view.try_po_by_s(a).unwrap();
            }
            assert!(ds.delete_keys("<c>", "<p>", &o, false).unwrap());
            let e = ds.term_id(&Term::iri(format!("e{n}"))).unwrap().unwrap();
            assert!(!ds.try_exists(c, p, e).unwrap());
            assert!(
                !view.try_exists(c, p, e).unwrap(),
                "after {n} reads: the view still has the deleted triple"
            );
        }
        cleanup(&path);
    }

    /// Overwrite header root slot `slot` of the file at `path` with `v`.
    fn poke_root(path: &std::path::Path, slot: usize, v: u64) {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.seek(SeekFrom::Start(16 + 8 * slot as u64)).unwrap();
        f.write_all(&v.to_le_bytes()).unwrap();
    }

    #[test]
    fn corrupt_header_counters_are_errors_not_aborts() {
        // Phase 6 R1 review: `open` sized allocations from header counters, so
        // a damaged count aborted the process (allocation failure) instead of
        // failing the open.
        let path = tmp("corrupt_counts");
        DiskStore::build_str(&path, 64, SMALL)
            .unwrap()
            .flush()
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for slot in [ROOT_PRED_COUNT, ROOT_ENTITY_COUNT, ROOT_LITERAL_COUNT] {
            for v in [u64::from(u32::MAX), 1 << 40] {
                std::fs::write(&path, &bytes).unwrap();
                poke_root(&path, slot, v);
                let err = DiskStore::open(&path, 64).err().expect("a corrupt count");
                assert!(err.to_string().contains("corrupt"), "{err}");
            }
        }
        // Counters that only size a buffer: the open and the reads still work
        // (the count itself is what the file says).
        for slot in [
            ROOT_TRIPLE_COUNT,
            ROOT_QUAD_COUNT,
            ROOT_DISTINCT_SUBJ,
            ROOT_DISTINCT_OBJ,
        ] {
            std::fs::write(&path, &bytes).unwrap();
            poke_root(&path, slot, 1 << 44);
            let ds = DiskStore::open(&path, 64).unwrap();
            assert_eq!(ds.try_iter_spo().unwrap().len(), 5);
            assert_eq!(ds.try_subject_keys().unwrap().len(), 2);
            assert_eq!(ds.try_object_keys().unwrap().len(), 5);
            assert!(ds.quads().unwrap().is_empty());
            let (_, mem) = ds.to_memory().unwrap();
            assert_eq!(mem.triple_count(), 5);
        }
        cleanup(&path);
    }

    #[test]
    fn dictionary_bulk_load_matches_per_id_resolution() {
        let path = tmp("dict_bulk");
        let mut content = String::new();
        for i in 0..250u32 {
            content.push_str(&format!(
                "<http://ex/s{i}> <http://ex/p{}> \"{}\" .\n",
                i % 3,
                "v".repeat(i as usize % 200)
            ));
        }
        let ds = DiskStore::build_str(&path, 32, &content).unwrap();
        let dict = ds.dictionary().unwrap();
        for id in 0..ds.entity_num() as u32 {
            assert_eq!(
                ds.id_to_string(id).unwrap().as_deref(),
                dict.id_to_string(id)
            );
        }
        for i in 0..ds.literal_num() as u32 {
            let id = LITERAL_FIRST_ID + i;
            assert_eq!(
                ds.id_to_string(id).unwrap().as_deref(),
                dict.id_to_string(id)
            );
        }
        for p in 0..ds.predicate_num() as u32 {
            assert_eq!(
                ds.predicate_to_string(p).unwrap().as_deref(),
                dict.predicate_to_string(p)
            );
        }
        cleanup(&path);
    }

    #[test]
    fn a_store_written_by_this_build_keeps_the_v1_header() {
        // Without a free-id list (reclamation off when it was created) the
        // header is a pre-Phase-6 one, byte for byte.
        let path = tmp("v1_header");
        let mut ds = DiskStore::open_with(&path, 64, false).unwrap();
        ds.insert_keys("<a>", "<p>", "\"x\"", true).unwrap();
        ds.flush().unwrap();
        drop(ds);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..8], super::super::format::MAGIC_V1);
        assert!(bytes[16 + 24 * 8..PAGE_SIZE].iter().all(|&b| b == 0));
        cleanup(&path);
    }

    // ---- Phase 6 R4: the free-id list ---------------------------------------

    #[test]
    fn a_new_store_keeps_a_free_list_and_v2_header() {
        use super::super::format::{FEATURES, FEATURE_FREE_IDS, MAGIC_V2};
        let path = tmp("v2_header");
        let mut ds = DiskStore::open_with(&path, 64, true).unwrap();
        assert!(ds.frees_ids());
        ds.insert_keys("<a>", "<p>", "\"x\"", true).unwrap();
        ds.flush().unwrap();
        drop(ds);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..8], MAGIC_V2);
        let off = 16 + FEATURES * 8;
        assert_eq!(&bytes[off..off + 8], &FEATURE_FREE_IDS.to_le_bytes());
        // Reopened: still on; an existing V1 file is never upgraded by open.
        assert!(DiskStore::open(&path, 64).unwrap().frees_ids());
        cleanup(&path);
        let v1 = tmp("v1_stays");
        drop(DiskStore::open_with(&v1, 64, false).unwrap());
        assert!(!DiskStore::open_with(&v1, 64, true).unwrap().frees_ids());
        cleanup(&v1);
    }

    /// Review disk#10: a commit held the pager's exclusive lock while it
    /// checksummed, wrote and fsynced its log and applied it, so every
    /// reader sharing the pager (the out-of-core dictionary, read-only
    /// views) waited for the whole commit. Now the log is written under a
    /// shared guard: with the commit parked inside its log write, a reader
    /// takes the lock and reads; the commit then finishes and is durable.
    #[test]
    fn readers_run_while_a_commit_writes_its_log() {
        use std::sync::mpsc::channel;
        let path = tmp("commit_shared");
        let _files = Files(path.clone());
        let mut ds = DiskStore::open_with(&path, 64, true).unwrap();
        for i in 0..200 {
            ds.insert_keys(&format!("<s{i}>"), "<p>", &format!("<o{i}>"), false)
                .unwrap();
        }
        let ds = Arc::new(ds);
        let (parked_tx, parked_rx) = channel::<()>();
        let (go_tx, go_rx) = channel::<()>();
        let committer = {
            let ds = Arc::clone(&ds);
            std::thread::spawn(move || {
                let _armed = super::super::pager::failpoints::park_next_wal_write(move || {
                    parked_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                });
                ds.commit()
            })
        };
        parked_rx.recv().unwrap(); // the commit is inside its log write
        let shared = ds.shared_pager();
        let readable = shared.try_read().is_ok();
        let read = readable.then(|| ds.try_iter_all().map(|t| t.len()));
        go_tx.send(()).unwrap();
        committer.join().unwrap().unwrap();
        assert!(
            readable,
            "a reader of the shared pager was locked out while the commit wrote its log"
        );
        assert_eq!(read.unwrap().unwrap(), 200);
        assert_eq!(
            ds.read_pager().dirty_pages(),
            0,
            "the batch was marked clean"
        );
        drop((ds, shared));
        let back = DiskStore::open(&path, 64).unwrap();
        assert_eq!(back.triple_count(), 200, "the commit is durable");
    }

    #[test]
    fn free_key_reuses_lowest_first_and_trims() {
        let path = tmp("free_key");
        let mut ds = DiskStore::open_with(&path, 64, true).unwrap();
        for i in 0..5 {
            ds.insert_keys(&format!("<s{i}>"), "<p>", &format!("<o{i}>"), false)
                .unwrap();
        }
        // Entities: s0=0 o0=1 s1=2 o1=3 ... s4=8 o4=9.
        assert_eq!(ds.term_limits()[0], 10);
        // A referenced term is kept.
        assert!(!ds.free_key(Space::Entity, "<s1>").unwrap());
        ds.delete_keys("<s1>", "<p>", "<o1>", false).unwrap();
        ds.delete_keys("<s4>", "<p>", "<o4>", false).unwrap();
        assert!(ds.free_key(Space::Entity, "<o1>").unwrap());
        assert!(ds.free_key(Space::Entity, "<s1>").unwrap());
        assert_eq!(ds.free_counts(), [2, 0, 0]);
        assert_eq!(ds.entity_num(), 8);
        // Freeing the two highest ids trims them instead.
        assert!(ds.free_key(Space::Entity, "<o4>").unwrap());
        assert!(ds.free_key(Space::Entity, "<s4>").unwrap());
        assert_eq!(ds.term_limits()[0], 8);
        assert_eq!(ds.free_counts(), [2, 0, 0]);
        assert!(!ds.free_key(Space::Entity, "<s4>").unwrap(), "gone");
        // New terms take 2, then 3, then extend.
        ds.insert_keys("<n0>", "<p>", "<n1>", false).unwrap();
        assert_eq!(ds.term_id(&Term::iri("n0")).unwrap(), Some(2));
        assert_eq!(ds.term_id(&Term::iri("n1")).unwrap(), Some(3));
        ds.insert_keys("<n2>", "<p>", "<n3>", false).unwrap();
        assert_eq!(ds.term_id(&Term::iri("n2")).unwrap(), Some(8));
        assert_eq!(ds.free_counts(), [0, 0, 0]);
        // The dictionary keeps ids with holes and survives a reopen.
        ds.delete_keys("<s0>", "<p>", "<o0>", false).unwrap();
        assert!(ds.free_key(Space::Entity, "<o0>").unwrap());
        ds.flush().unwrap();
        drop(ds);
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.free_counts(), [1, 0, 0]);
        let dict = ds.dictionary().unwrap();
        assert_eq!(dict.entity_id("<o0>"), None);
        assert_eq!(dict.entity_id("<n2>"), Some(8));
        assert_eq!(dict.entity_num(), ds.entity_num());
        let lazy = ds.lazy_dictionary();
        assert_eq!(lazy.term(1), None, "a hole resolves to nothing");
        assert_eq!(lazy.entity_num(), ds.entity_num());
        cleanup(&path);
    }
}
