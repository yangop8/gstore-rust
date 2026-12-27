//! An out-of-core dictionary backend over the on-disk B+trees.
//!
//! Mirrors gStore resolving terms through its `entity2id`/`id2entity` (and the
//! literal/predicate) trees via the buffer cache, rather than holding the whole
//! string dictionary in RAM. A [`DiskDict`] plugs into [`crate::dict::Dictionary`]
//! as its [`DiskTermSource`] (contract C4); the query engine then runs over
//! `&Dictionary` unchanged while only the *looked-up* strings become resident.
//!
//! ## Residency / memory
//! * **id → string** (result rows, FILTER values): read from the `id2*`
//!   [`IvArray`] in place ([`IvArray::get_with`], no intermediate copy) into a
//!   shared `Arc<str>`, kept in a bounded [`TermCache`] (64 MiB by default).
//!   [`resolve_uncached`](DiskTermSource::resolve_uncached) (the keys of a
//!   big sort, read once) is served from that cache but does not add to it:
//!   a sort of many distinct terms would otherwise leave each of them cached,
//!   one small block per term between the blocks the query frees.
//! * **what texts hold** (FILTERs that look for a constant in them): an eighth
//!   of the budget for strings is a table of [`TextMarks`], which tells for most
//!   terms that a constant is not in their text, without the string
//!   ([`visit_texts`](DiskTermSource::visit_texts)). There is none where the
//!   eighth is less than 512 KiB.
//! * **string → id** (query constants): the `*2id` B+tree
//!   ([`BTree::get_with`]), kept in a bounded [`KeyCache`] (12 MiB by
//!   default). A key the tree does not hold — typically a computed value a
//!   query turns into an id per row — is remembered in a bounded
//!   absent-key cache (4 MiB by default), valid only while the pages are
//!   at the [write generation](Pager::write_generation) it was looked up
//!   at: any page write (a term interned by any path, a triple written)
//!   and any rolled-back operation moves it, so a term written since is
//!   never reported absent. [`intern`](DiskTermSource::intern) neither
//!   probes nor fills that cache (its own page writes would empty it
//!   anyway).
//! * [`prefetch`](DiskTermSource::prefetch) and
//!   [`resolve_sorted`](DiskTermSource::resolve_sorted) take ids sorted
//!   ascending and read them with [`IvArray::for_each_key`]: one directory
//!   page serves 32 consecutive ids, pages are visited in file order, and only
//!   the requested slots are decoded (an unrequested neighbour's overflow chain
//!   is never read, so its damage cannot fail the batch).
//!
//! The caches are bounded by bytes and evict with CLOCK, so a long-running
//! reader stays within its budget however many terms it touches; strings are
//! handed out as `Arc<str>` (nothing is leaked).
//!
//! A read takes the caches' epoch *before* it reads the pages and caches
//! what it read at that epoch ([`TermCache::insert_at`]); a free moves the
//! epoch under the pager's write lock. So a value read before a free is
//! never cached after it, whatever the interleaving of readers and frees
//! (review disk#6, conc#12, db#20; the check runs under the cache shard's
//! lock, see [`crate::dict::cache`]). The marks of the texts are of one epoch
//! too: a read takes the table of the epoch with it, and notes a mark there.
//! Once the epoch has moved, the next reader gets a new table, and nobody asks
//! the old one again.
//!
//! ## Interning (Stream mode)
//! [`intern`](DiskTermSource::intern) adds a term through the shared pager:
//! its id is the lowest free id of its space when the file has the
//! `FREE_IDS` feature and one is free, else the next id (the header's count
//! root, the space's high-water mark) — written as `id2*`, then `*2id`, then
//! the roots, in **one** pager operation under the pager write lock — so a
//! crash or an error leaves the term wholly there or wholly absent, never an
//! id the count does not cover. It touches neither the triple indexes nor
//! the `DiskTriples` writer gate (C8: gate → pager is never inverted): a term
//! is written before any triple that uses it, and one whose triple never
//! comes (a rolled-back transaction, a crash) is a harmless orphan. Every new
//! term bumps the [`generation`](DiskTermSource::generation); since an intern
//! only *adds* a key and an id, nothing cached changes meaning, so the
//! term and key caches are updated in place (the new term goes in) instead
//! of being emptied; the absent-key cache forgets every absence, as after
//! any page write (above).
//!
//! ## Freeing (R4, `FREE_IDS`)
//! [`free`](DiskTermSource::free) removes a term — its `*2id` entry and its
//! `id2*` slot — and releases its id in the same pager operation: into the
//! `FREE_IDS` tree (header slot 22; keys `space tag ‖ be32(index)`, so the
//! lowest free id of a space is the tree's first key with its tag) with the
//! space's `FREE_COUNT_*` root, or, for the space's highest id, by lowering
//! the count root — and every free id that becomes the highest with it (the
//! trim cascade). A free changes what an id and a key mean, so it moves both
//! the generation and the caches' epoch (emptying the term and key caches;
//! its page writes empty the absent-key cache). A file
//! without the feature (every pre-Phase-6 file) keeps reclamation off: `free`
//! answers `Ok(false)` and writes nothing; `gcompact --enable-reclaim`
//! upgrades it. The caller (`DiskTriples::free_ids`, under the writer gate)
//! guarantees the term is unreferenced.
//!
//! Read errors are returned (`Err`); the [`Dictionary`](crate::dict::Dictionary)
//! front end notes the ones it cannot return in the running statement's read
//! scope (contract C2).

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use crate::dict::cache::{
    split_key_budget, AbsentKeyCache, KeyCache, TermCache, DEFAULT_KEY_CACHE_BYTES,
    DEFAULT_TERM_CACHE_BYTES,
};
use crate::dict::text_marks::Mark;
use crate::dict::{CacheStats, DiskTermSource, Space, TextMarks, TextSieve};
use crate::error::{GStoreError, Result};

use super::bptree::{be32, de32, BTree};
use super::format::{
    ENTITY2ID, FEATURE_FREE_IDS, FREE_COUNT_E, FREE_COUNT_L, FREE_COUNT_P, FREE_IDS, ID2ENTITY,
    ID2LITERAL, ID2PREDICATE, LITERAL2ID, PREDICATE2ID, ROOT_ENTITY_COUNT, ROOT_LITERAL_COUNT,
    ROOT_PRED_COUNT,
};
use super::ivarray::{self, IvArray};
use super::pager::{Pager, PagerOp};

// ---- the free-id list (FREE_IDS, slot 22) ------------------------------------

/// The `FREE_IDS` tree: 5-byte keys `space tag ‖ be32(index)` (index = id
/// minus the space's first id), empty values.
pub(crate) fn free_tree() -> BTree {
    BTree::with_fixed_shape(FREE_IDS, 5, 0)
}

/// The `FREE_IDS` key tag of `space`.
fn space_tag(space: Space) -> u8 {
    match space {
        Space::Entity => b'E',
        Space::Literal => b'L',
        Space::Predicate => b'P',
    }
}

fn free_key(space: Space, index: u32) -> [u8; 5] {
    let mut k = [0u8; 5];
    k[0] = space_tag(space);
    k[1..5].copy_from_slice(&be32(index));
    k
}

/// The header root holding the number of free ids of `space`.
pub(crate) fn free_count_root(space: Space) -> usize {
    match space {
        Space::Entity => FREE_COUNT_E,
        Space::Literal => FREE_COUNT_L,
        Space::Predicate => FREE_COUNT_P,
    }
}

/// Whether the file behind `pager` keeps a free-id list (feature
/// `FREE_IDS`): only then are ids freed and reused.
pub(crate) fn frees_ids(pager: &Pager) -> bool {
    pager.features() & FEATURE_FREE_IDS != 0
}

/// The id-space roots of `space`: `(allocated, free)` — the high-water mark
/// (one past the highest index ever handed out and not trimmed) and the
/// number of free indices below it.
pub(crate) fn space_roots(pager: &Pager, space: Space) -> (u64, u64) {
    (
        pager.root(count_root(space)),
        if frees_ids(pager) {
            pager.root(free_count_root(space))
        } else {
            0
        },
    )
}

/// Hand out the id of a new term of `space`, inside the caller's pager
/// operation: the lowest free id when the file keeps a free list and one is
/// free, else the next one (bounded like the in-memory dictionary, and by
/// the `id2*` array's capacity). The roots are updated; the caller writes
/// the term.
pub(crate) fn allocate_id(pager: &mut Pager, space: Space) -> Result<u32> {
    if frees_ids(pager) && pager.root(free_count_root(space)) > 0 {
        let tree = free_tree();
        match tree.first_with_prefix(pager, &[space_tag(space)])? {
            Some((k, _)) if k.len() == 5 => {
                let index = de32(&k[1..5]);
                tree.delete(pager, &k)?;
                let n = pager.root(free_count_root(space));
                pager.set_root(free_count_root(space), n.saturating_sub(1));
                return Ok(space.first_id() + index);
            }
            Some(_) => {
                return Err(GStoreError::Database(
                    "corrupt free-id list: a key has the wrong length".into(),
                ))
            }
            // The count said "free" but the list is empty: repair the count.
            None => pager.set_root(free_count_root(space), 0),
        }
    }
    let slot = count_root(space);
    let next = pager.root(slot);
    let id = match space {
        Space::Entity => crate::dict::checked_entity_id(next)?,
        Space::Literal => crate::dict::checked_literal_id(next)?,
        Space::Predicate => crate::dict::checked_predicate_id(next)?,
    };
    if next >= ivarray::CAPACITY as u64 {
        return Err(GStoreError::Database(format!(
            "the on-disk {} dictionary is full ({} ids)",
            space.name(),
            ivarray::CAPACITY
        )));
    }
    pager.set_root(slot, next + 1);
    Ok(id)
}

/// Release index `index` of `space` (its term already removed), inside the
/// caller's pager operation: the highest index lowers the high-water mark,
/// with every free index that becomes the highest (the trim cascade); any
/// other goes into the free list.
fn release_index(pager: &mut Pager, space: Space, index: u32) -> Result<()> {
    let tree = free_tree();
    let mut alloc = pager.root(count_root(space));
    let mut free = pager.root(free_count_root(space));
    if u64::from(index) + 1 == alloc {
        alloc -= 1;
        while alloc > 0 {
            let k = free_key(space, (alloc - 1) as u32);
            if !tree.delete(pager, &k)? {
                break;
            }
            free = free.saturating_sub(1);
            alloc -= 1;
        }
        pager.set_root(count_root(space), alloc);
    } else {
        tree.insert(pager, &free_key(space, index), b"")?;
        free += 1;
    }
    pager.set_root(free_count_root(space), free);
    Ok(())
}

/// Remove the term of id `id` in `space` from `key_tree` (`*2id`) and
/// `array` (`id2*`) and release the id, inside the caller's pager
/// operation. `Ok(false)` — nothing written — when the file keeps no free
/// list or `id` names no term.
pub(crate) fn free_term_in(
    pager: &mut Pager,
    space: Space,
    id: u32,
    key_tree: &BTree,
    array: &IvArray,
) -> Result<bool> {
    if !frees_ids(pager) {
        return Ok(false);
    }
    let Some(index) = id.checked_sub(space.first_id()) else {
        return Ok(false);
    };
    if u64::from(index) >= pager.root(count_root(space)) {
        return Ok(false);
    }
    let Some(key) = array.get(pager, index)? else {
        return Ok(false);
    };
    key_tree.delete(pager, &key)?;
    array.delete(pager, index)?;
    release_index(pager, space, index)?;
    Ok(true)
}

/// Turn the free-id list on for the file behind `pager` (a new database, or
/// `gcompact --enable-reclaim`): the feature bit and `MAGIC_V2` reach the
/// file with the next committed flush, together with the (empty) list.
pub(crate) fn enable_free_ids(pager: &mut Pager) -> Result<()> {
    if frees_ids(pager) {
        return Ok(());
    }
    pager.enable_feature(FEATURE_FREE_IDS)?;
    for space in Space::ALL {
        pager.set_root(free_count_root(space), 0);
    }
    Ok(())
}

/// Out-of-core dictionary: resolves str↔id from the on-disk B+trees on demand.
pub struct DiskDict {
    /// Shared with the owning `DiskStore`, so both read through one page cache.
    /// Resolution only takes the read guard, so it runs alongside other readers.
    pager: Arc<RwLock<Pager>>,
    entity2id: BTree,
    literal2id: BTree,
    predicate2id: BTree,
    id2entity: IvArray,
    id2literal: IvArray,
    id2predicate: IvArray,
    /// The allocated term counts (the high-water mark of each space, minus
    /// its first id: holes included); set by [`intern`](DiskTermSource::intern)
    /// and [`free`](DiskTermSource::free) once the pages hold the change.
    entity_count: AtomicUsize,
    literal_count: AtomicUsize,
    pred_count: AtomicUsize,
    /// The free ids below each space's high-water mark (`FREE_COUNT_*`).
    free_counts: [AtomicUsize; 3],
    terms: TermCache,
    /// The marks of the texts read since the caches' epoch came to be (see the
    /// module docs).
    marks: RwLock<EpochMarks>,
    /// How large the table of marks may get; 0: none is kept.
    marks_bytes: usize,
    keys: KeyCache,
    /// Keys the `*2id` trees do not hold, by pager write generation (see
    /// the module docs).
    absent: AbsentKeyCache,
    /// The public generation (see [`DiskTermSource::generation`]): bumped by
    /// every term interned through this backend.
    generation: AtomicU64,
    /// The caches' epoch: moves only when a cached key or id may have
    /// changed meaning (a freed id, R4), which empties the term and key
    /// caches. An intern only adds, so it leaves this alone and updates them
    /// in place. (The absent-key cache follows the pager's write generation
    /// instead.)
    cache_epoch: AtomicU64,
    /// Whether [`intern`](DiskTermSource::intern) may write new terms (see
    /// [`writable`](Self::writable)); a read-only backend answers existing
    /// keys only and refuses new ones.
    writable: bool,
    /// Asked before every write (see [`with_write_check`](Self::with_write_check)).
    write_check: Option<WriteCheck>,
    /// Test hook: called by a cache-filling read between reading the pages
    /// and caching what it read, so a test can park the read there and run
    /// a free meanwhile (review disk#6).
    #[cfg(test)]
    read_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// The marks of one epoch; none as long as nobody has asked for them.
#[derive(Default)]
struct EpochMarks {
    epoch: u64,
    table: Option<Arc<TextMarks>>,
}

/// The bytes for marks and for strings out of a budget of `term_bytes`: an
/// eighth of it and the rest.
fn split_term_budget(term_bytes: usize) -> (usize, usize) {
    let marks = TextMarks::bytes_within(term_bytes / 8);
    (marks, term_bytes - marks)
}

/// What a writable [`DiskDict`] asks before it writes a term: `Err` refuses
/// the write (the store sharing the pager is broken).
pub type WriteCheck = Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// A term write whose operation could not be ended: ending it commits the
/// page cache when the operation outgrew it, and that commit failed. The
/// term's pages stay in the cache, applied, but this backend's counts and
/// caches do not know them — and the commit carried the triple store's
/// applied writes too. So the shared pager is marked failed (the first
/// reason wins; a commit that failed after its write-ahead log got its name
/// failed it already), which breaks the
/// [`DiskTriples`](super::DiskTriples) sharing it: nothing more is written
/// until the database is reopened, and the reopen replays the log.
fn fail_shared_pager(pager: &Pager, e: GStoreError) -> GStoreError {
    pager.mark_failed(format!("committing a dictionary term write failed ({e})"));
    match e {
        e @ GStoreError::StorageFailed(_) => e,
        e => GStoreError::StorageFailed(
            pager
                .failure()
                .map_or_else(|| e.to_string(), str::to_string),
        ),
    }
}

impl DiskDict {
    /// Build a backend sharing `pager` with its `DiskStore`. The `BTree` handles
    /// are copies of the store's dictionary trees; `*_count` are the live term
    /// counts captured when the backend is created. The caches get the default
    /// budgets (see [`with_cache_budgets`](Self::with_cache_budgets)).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pager: Arc<RwLock<Pager>>,
        entity2id: BTree,
        literal2id: BTree,
        predicate2id: BTree,
        id2entity: IvArray,
        id2literal: IvArray,
        id2predicate: IvArray,
        entity_count: usize,
        literal_count: usize,
        pred_count: usize,
    ) -> DiskDict {
        let (marks_bytes, term_bytes) = split_term_budget(DEFAULT_TERM_CACHE_BYTES);
        DiskDict {
            pager,
            entity2id,
            literal2id,
            predicate2id,
            id2entity,
            id2literal,
            id2predicate,
            entity_count: AtomicUsize::new(entity_count),
            literal_count: AtomicUsize::new(literal_count),
            pred_count: AtomicUsize::new(pred_count),
            free_counts: Default::default(),
            terms: TermCache::new(term_bytes),
            marks: RwLock::default(),
            marks_bytes,
            keys: KeyCache::new(split_key_budget(DEFAULT_KEY_CACHE_BYTES).0),
            absent: AbsentKeyCache::new(split_key_budget(DEFAULT_KEY_CACHE_BYTES).1),
            generation: AtomicU64::new(0),
            cache_epoch: AtomicU64::new(0),
            writable: false,
            write_check: None,
            #[cfg(test)]
            read_hook: None,
        }
    }

    /// Let this backend intern new terms through the shared pager (Stream
    /// mode: the dictionary of a database whose store is a
    /// [`DiskTriples`](super::DiskTriples) over the same pager). A backend is
    /// read-only by default — [`DiskStore::lazy_dictionary`](super::DiskStore::lazy_dictionary)
    /// and views must never write.
    pub fn writable(mut self) -> DiskDict {
        self.writable = true;
        self
    }

    /// A backend over the dictionary structures of the `kvstore.kv` behind
    /// `pager` (e.g. [`DiskStore::shared_pager`](super::DiskStore::shared_pager)),
    /// with the term counts read from its header now.
    pub fn open_shared(pager: Arc<RwLock<Pager>>) -> Result<DiskDict> {
        let (counts, free) = {
            let p = Pager::lock_read(&pager);
            let dense = |slot: usize, what: &str| -> Result<usize> {
                let n = p.root(slot);
                if n > ivarray::CAPACITY as u64 {
                    return Err(GStoreError::Database(format!(
                        "corrupt kvstore header: {what} count {n} exceeds the id capacity {}",
                        ivarray::CAPACITY
                    )));
                }
                Ok(n as usize)
            };
            let counts = (
                dense(ROOT_ENTITY_COUNT, "entity")?,
                dense(ROOT_LITERAL_COUNT, "literal")?,
                dense(ROOT_PRED_COUNT, "predicate")?,
            );
            let free = Space::ALL.map(|s| space_roots(&p, s).1 as usize);
            (counts, free)
        };
        let dd = DiskDict::new(
            pager,
            BTree::new(ENTITY2ID),
            BTree::new(LITERAL2ID),
            BTree::new(PREDICATE2ID),
            IvArray::new(ID2ENTITY),
            IvArray::new(ID2LITERAL),
            IvArray::new(ID2PREDICATE),
            counts.0,
            counts.1,
            counts.2,
        );
        for (cell, n) in dd.free_counts.iter().zip(free) {
            cell.store(n, Ordering::Release);
        }
        Ok(dd)
    }

    /// Set the free-id counts (a store building a backend over its pager
    /// passes the header's).
    pub(crate) fn with_free_counts(self, free: [usize; 3]) -> DiskDict {
        for (cell, n) in self.free_counts.iter().zip(free) {
            cell.store(n, Ordering::Release);
        }
        self
    }

    /// The index of `space` in per-space arrays.
    fn space_index(space: Space) -> usize {
        match space {
            Space::Entity => 0,
            Space::Literal => 1,
            Space::Predicate => 2,
        }
    }

    /// The number of free ids of `space` below its high-water mark.
    pub fn free_count(&self, space: Space) -> usize {
        self.free_counts[Self::space_index(space)].load(Ordering::Acquire)
    }

    /// The allocated count (high-water mark) of `space`.
    fn allocated(&self, space: Space) -> usize {
        self.count_cell(space).load(Ordering::Acquire)
    }

    /// Re-read `space`'s roots after a write (under the write guard).
    fn reload_roots(&self, pager: &Pager, space: Space) {
        let (alloc, free) = space_roots(pager, space);
        self.count_cell(space)
            .store(alloc as usize, Ordering::Release);
        self.free_counts[Self::space_index(space)].store(free as usize, Ordering::Release);
    }

    /// Ask `check` before every term this backend writes, and refuse the
    /// write when it fails: the dictionary of a Stream-mode database shares
    /// its pager with a [`DiskTriples`](super::DiskTriples), and once that
    /// store is broken (a commit failed part-way, its applied pages still in
    /// the cache) nothing may write through the pager — ending a write
    /// operation can flush the cache, making the failed commit durable.
    pub fn with_write_check(mut self, check: WriteCheck) -> DiskDict {
        self.write_check = Some(check);
        self
    }

    /// Replace the caches with empty ones of the given byte budgets
    /// (`id → string` and `string → id`; the former with the marks of the
    /// texts, an eighth of it, the latter split between known and absent keys,
    /// three quarters to one quarter).
    pub fn with_cache_budgets(mut self, term_bytes: usize, key_bytes: usize) -> DiskDict {
        let (known, absent) = split_key_budget(key_bytes);
        let (marks_bytes, term_bytes) = split_term_budget(term_bytes);
        self.terms = TermCache::new(term_bytes);
        self.marks = RwLock::default();
        self.marks_bytes = marks_bytes;
        self.keys = KeyCache::new(known);
        self.absent = AbsentKeyCache::new(absent);
        self
    }

    /// The `id2*` array of `space`.
    fn array(&self, space: Space) -> &IvArray {
        match space {
            Space::Entity => &self.id2entity,
            Space::Literal => &self.id2literal,
            Space::Predicate => &self.id2predicate,
        }
    }

    /// The allocated-count cell of `space`.
    fn count_cell(&self, space: Space) -> &AtomicUsize {
        match space {
            Space::Entity => &self.entity_count,
            Space::Literal => &self.literal_count,
            Space::Predicate => &self.pred_count,
        }
    }

    /// The allocated counts (high-water marks) as `(entities, literals,
    /// predicates)`.
    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.allocated(Space::Entity),
            self.allocated(Space::Literal),
            self.allocated(Space::Predicate),
        )
    }

    /// The allocated and free counts of every space — what a store compares
    /// with its header to tell whether this backend is current.
    pub fn header_state(&self) -> [(usize, usize); 3] {
        Space::ALL.map(|s| (self.allocated(s), self.free_count(s)))
    }

    /// Write the new term `key` of `space` inside the caller's pager
    /// operation: checked again under the write lock (an existing key answers
    /// its id and `false`), then its id — the lowest free one, else the next
    /// (see [`allocate_id`]) — as `id2*`, `*2id` and the roots. Returns
    /// `(id, new)`.
    fn intern_in(&self, pager: &mut Pager, space: Space, key: &str) -> Result<(u32, bool)> {
        let tree = self.tree(space);
        let found = tree.get_with(pager, key.as_bytes(), |v| {
            <[u8; 4]>::try_from(v).map(u32::from_be_bytes)
        })?;
        match found {
            Some(Ok(id)) => return Ok((id, false)),
            Some(Err(_)) => {
                return Err(GStoreError::Database(format!(
                    "corrupt {} dictionary entry for key {key:?}",
                    space.name()
                )))
            }
            None => {}
        }
        let id = allocate_id(pager, space)?;
        // The array key is the id relative to the space's first id (literal
        // ids are public ids, offset by LITERAL_FIRST_ID).
        self.array(space)
            .insert(pager, id - space.first_id(), key.as_bytes())?;
        tree.insert(pager, key.as_bytes(), &be32(id))?;
        Ok((id, true))
    }

    fn tree(&self, space: Space) -> &BTree {
        match space {
            Space::Entity => &self.entity2id,
            Space::Literal => &self.literal2id,
            Space::Predicate => &self.predicate2id,
        }
    }

    /// The `id2*` array of `space` and the array key of public id `id`
    /// (`None` for an id outside the space's allocated range — bounded by
    /// the high-water mark, not the live count: freed ids leave holes).
    fn slot(&self, space: Space, id: u32) -> Option<(&IvArray, u32)> {
        let key = id.checked_sub(space.first_id())?;
        if key as usize >= self.allocated(space) {
            return None;
        }
        Some((self.array(space), key))
    }

    fn pager(&self) -> std::sync::RwLockReadGuard<'_, Pager> {
        // Poison-tolerant, as every user of a shared pager (review conc#8).
        Pager::lock_read(&self.pager)
    }

    /// Run the test hook (see `read_hook`).
    #[inline]
    fn after_read(&self) {
        #[cfg(test)]
        if let Some(hook) = &self.read_hook {
            hook();
        }
    }

    /// The caches' epoch now: taken by a read before it reads the pages,
    /// and passed with what it caches (see the module docs).
    fn epoch(&self) -> u64 {
        self.cache_epoch.load(Ordering::Acquire)
    }

    /// The marks of the texts as they are at `epoch`, taken before the texts are
    /// read; `None` if none are kept, or no longer for that epoch.
    fn marks_at(&self, epoch: u64) -> Option<Arc<TextMarks>> {
        if self.marks_bytes == 0 {
            return None;
        }
        // (The table is whole whatever happened to a thread that held the lock.)
        let marks = self.marks.read().unwrap_or_else(|e| e.into_inner());
        if marks.epoch > epoch {
            return None;
        }
        if marks.epoch == epoch && marks.table.is_some() {
            return marks.table.clone();
        }
        drop(marks);
        let mut marks = self.marks.write().unwrap_or_else(|e| e.into_inner());
        if marks.epoch > epoch {
            return None;
        }
        if marks.epoch < epoch {
            *marks = EpochMarks { epoch, table: None };
        }
        let new = || Arc::new(TextMarks::new(self.marks_bytes));
        Some(Arc::clone(marks.table.get_or_insert_with(new)))
    }

    /// Read the strings of `keys` (array keys, ascending, within `arr`'s
    /// range), handing each to `f` with its public id. Only the requested
    /// slots are decoded ([`IvArray::for_each_key`]): directory pages are
    /// visited in file order, once per run of keys they serve, and an
    /// unrequested neighbour's overflow chain is never read.
    fn read_keys(
        &self,
        pager: &Pager,
        arr: &IvArray,
        first: u32,
        keys: &[u32],
        f: &mut dyn FnMut(u32, Arc<str>),
    ) -> Result<()> {
        arr.for_each_key(pager, keys, |k, v| f(first + k, decode(v)))
    }
}

/// The header root holding the allocated count of `space`.
fn count_root(space: Space) -> usize {
    match space {
        Space::Entity => ROOT_ENTITY_COUNT,
        Space::Literal => ROOT_LITERAL_COUNT,
        Space::Predicate => ROOT_PRED_COUNT,
    }
}

/// Dictionary keys are written from `&str`, so they are UTF-8; a damaged one
/// still decodes (lossily) rather than failing the whole query.
fn decode(bytes: &[u8]) -> Arc<str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Arc::from(s),
        Err(_) => Arc::from(String::from_utf8_lossy(bytes).as_ref()),
    }
}

/// The same without a copy. (`from_utf8_lossy` alone looks through valid text
/// more slowly.)
fn text_of(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

impl DiskDict {
    /// The absent-key cache's `(hits, misses, evictions, invalidations)`
    /// (see the module docs; an invalidation is a page write it saw).
    #[cfg(test)]
    fn absent_key_counters(&self) -> (u64, u64, u64, u64) {
        self.absent.counters()
    }

    /// Key → id through the key cache and the `*2id` tree; with
    /// `use_absent`, also through the absent-key cache (probed, and filled
    /// on a miss — see the module docs).
    fn lookup_key(&self, space: Space, key: &str, use_absent: bool) -> Result<Option<u32>> {
        let epoch = self.epoch();
        if let Some(id) = self.keys.get_at(space, key, epoch) {
            return Ok(Some(id));
        }
        let (found, write_gen) = {
            let pager = self.pager();
            // Read under the read guard: no page changes while it is held.
            let write_gen = pager.write_generation();
            if use_absent && self.absent.contains_at(space, key, write_gen) {
                return Ok(None);
            }
            // The literal tree stores the *public* id (offset by LITERAL_FIRST_ID).
            let found = self.tree(space).get_with(&pager, key.as_bytes(), |v| {
                <[u8; 4]>::try_from(v).map(u32::from_be_bytes)
            })?;
            (found, write_gen)
        };
        self.after_read();
        match found {
            None => {
                if use_absent {
                    self.absent.insert_at(space, key, write_gen);
                }
                Ok(None)
            }
            Some(Ok(id)) => {
                self.keys.insert_at(space, key, id, epoch);
                Ok(Some(id))
            }
            Some(Err(_)) => Err(GStoreError::Database(format!(
                "corrupt {} dictionary entry for key {key:?}",
                space.name()
            ))),
        }
    }

    /// Id → string through the term cache, then the `id2*` array; with
    /// `admit`, a string read from the array is cached (at the epoch taken
    /// before the read, see the module docs).
    fn resolve_in(&self, space: Space, id: u32, admit: bool) -> Result<Option<Arc<str>>> {
        let epoch = self.epoch();
        if let Some(s) = self.terms.get_at(space, id, epoch) {
            return Ok(Some(s));
        }
        let Some((arr, key)) = self.slot(space, id) else {
            return Ok(None);
        };
        let s = arr.get_with(&self.pager(), key, decode)?;
        if admit {
            self.after_read();
            if let Some(s) = &s {
                self.terms.insert_at(space, id, Arc::clone(s), epoch);
            }
        }
        Ok(s)
    }
}

impl DiskTermSource for DiskDict {
    /// Through the key cache, then the absent-key cache, then the tree (see
    /// the module docs).
    fn lookup(&self, space: Space, key: &str) -> Result<Option<u32>> {
        self.lookup_key(space, key, true)
    }

    fn resolve(&self, space: Space, id: u32) -> Result<Option<Arc<str>>> {
        self.resolve_in(space, id, true)
    }

    /// Through the term cache like [`resolve`](DiskTermSource::resolve),
    /// but a string read from the pages is not cached.
    fn resolve_uncached(&self, space: Space, id: u32) -> Result<Option<Arc<str>>> {
        self.resolve_in(space, id, false)
    }

    /// Straight from the `id2*` array, a directory page at a time under one
    /// read lock of the pager, past the term cache.
    fn visit_sorted(&self, space: Space, ids: &[u32], f: &mut dyn FnMut(u32, &str)) -> Result<()> {
        let first = space.first_id();
        let limit = first.saturating_add(self.allocated(space) as u32);
        let keys: Vec<u32> = ids
            .iter()
            .filter(|&&id| (first..limit).contains(&id))
            .map(|&id| id - first)
            .collect();
        self.array(space)
            .for_each_key(&self.pager(), &keys, |key, v| f(first + key, &text_of(v)))
    }

    /// First the marks of the texts, then the term cache if they are to be
    /// `cached`, and the others straight from the `id2*` array in the order of
    /// the ids, as [`visit_sorted`](DiskTermSource::visit_sorted) reads them. With a
    /// `sieve` the marks of all that are read are noted, and the string of a text
    /// that the sieve is not for goes into the cache only if its mark may be gone
    /// the next time (its entry was another's); else the mark speaks for it.
    fn visit_texts(
        &self,
        space: Space,
        ids: &[u32],
        sieve: Option<&TextSieve>,
        cached: bool,
        f: &mut dyn FnMut(usize, &str),
    ) -> Result<usize> {
        // Before anything is read (see the module docs).
        let epoch = self.epoch();
        let marks = sieve.and_then(|sieve| Some((sieve, self.marks_at(epoch)?)));
        let admits = |i: usize| match &marks {
            Some((sieve, marks)) => marks
                .get(space, ids[i])
                .is_none_or(|mark| sieve.admits(mark)),
            None => true,
        };
        // The same once the string is read, and whether to cache that.
        let passes = |i: usize, key: &str| match &marks {
            Some((sieve, marks)) => match marks.get(space, ids[i]) {
                Some(mark) => (sieve.admits(mark), true),
                None => {
                    let mark = Mark::of_key(key);
                    let stays = marks.set(space, ids[i], mark);
                    let passes = sieve.admits(mark);
                    (passes, passes || !stays)
                }
            },
            None => (true, true),
        };
        // The numbers of the ids whose strings are needed, then of those that are
        // to be read from the pages.
        let mut wanted: Vec<usize> = (0..ids.len()).filter(|&i| admits(i)).collect();
        let spared = ids.len() - wanted.len();
        if cached {
            let mut missing = Vec::new();
            let of_wanted = wanted.iter().map(|&i| ids[i]);
            let terms = &self.terms;
            terms.get_many_at(space, of_wanted, epoch, &mut missing, &mut |at, key| {
                if passes(wanted[at], &key).0 {
                    f(wanted[at], &key);
                }
            });
            for number in &mut missing {
                *number = wanted[*number];
            }
            wanted = missing;
        }
        let first = space.first_id();
        let allocated = self.allocated(space);
        wanted.retain(|&i| {
            let index = ids[i].checked_sub(first);
            index.is_some_and(|index| (index as usize) < allocated)
        });
        if wanted.is_empty() {
            return Ok(spared);
        }
        wanted.sort_unstable_by_key(|&i| ids[i]);
        let keys: Vec<u32> = wanted.iter().map(|&i| ids[i] - first).collect();
        let mut at = wanted.iter().peekable();
        let read = |key: u32, v: &[u8]| {
            let id = first + key;
            let text = text_of(v);
            // (Smaller ids name no term, or are done with.)
            while at.next_if(|&&i| ids[i] < id).is_some() {}
            let Some(&i) = at.next() else {
                return;
            };
            let (passes, keep) = passes(i, &text);
            if cached && keep {
                self.terms.insert_at(space, id, Arc::from(&*text), epoch);
            }
            if !passes {
                return;
            }
            f(i, &text);
            // (An id may be there more than once.)
            while let Some(&i) = at.next_if(|&&i| ids[i] == id) {
                f(i, &text);
            }
        };
        self.array(space).for_each_key(&self.pager(), &keys, read)?;
        Ok(spared)
    }

    fn text_marks(&self) -> Option<Arc<TextMarks>> {
        self.marks_at(self.epoch())
    }

    /// An existing key answers its id (no write). A new one is written
    /// through the shared pager as one operation under its write lock (see
    /// the module docs), then cached and counted, and the generation moves.
    /// An error (an exhausted id space, an over-long key, a write failure)
    /// rolls the operation back: nothing of the term stays in the pages.
    fn intern(&self, space: Space, key: &str) -> Result<u32> {
        // Not through the absent-key cache: a new term's page writes would
        // empty it anyway (see the module docs).
        if let Some(id) = self.lookup_key(space, key, false)? {
            return Ok(id);
        }
        if !self.writable {
            return Err(GStoreError::Database(format!(
                "this out-of-core dictionary is read-only: cannot intern a new {} term",
                space.name()
            )));
        }
        if let Some(check) = &self.write_check {
            check()?;
        }
        let (id, new, epoch) = {
            let mut guard = Pager::lock_write(&self.pager);
            // The epoch the pages are at: a free moves it only under this
            // lock, so what this intern caches below is current at it.
            let epoch = self.epoch();
            let mut op = PagerOp::begin(&mut guard);
            // A panic (a bug) is rolled back like an error instead of
            // unwinding through the write guard, which would poison the
            // pager for every reader sharing it.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.intern_in(&mut op, space, key)
            }))
            .unwrap_or_else(|_| {
                Err(GStoreError::Database(
                    "interning a dictionary term panicked and was rolled back".into(),
                ))
            });
            match outcome {
                Ok(r) => {
                    if let Err(e) = op.commit() {
                        return Err(fail_shared_pager(&guard, e));
                    }
                    if r.1 {
                        // Visible to readers only now that the pages hold it.
                        self.reload_roots(&guard, space);
                    }
                    (r.0, r.1, epoch)
                }
                Err(e) => {
                    drop(op); // rolls the pages and the header back
                    return Err(e);
                }
            }
        };
        if new {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.keys.insert_at(space, key, id, epoch);
        self.terms.insert_at(space, id, Arc::from(key), epoch);
        Ok(id)
    }

    /// Remove the term of `id` and free the id (see the module docs), as one
    /// pager operation under the write lock; then the generation and the
    /// caches' epoch move. `Ok(false)` when the file keeps no free list (a
    /// pre-Phase-6 file: reclamation is off) or `id` names no term. A
    /// read-only backend, or one whose store is broken, refuses.
    fn free(&self, space: Space, id: u32) -> Result<bool> {
        if !self.writable {
            return Err(GStoreError::Database(format!(
                "this out-of-core dictionary is read-only: cannot free a {} id",
                space.name()
            )));
        }
        if let Some(check) = &self.write_check {
            check()?;
        }
        let freed = {
            let mut guard = Pager::lock_write(&self.pager);
            if !frees_ids(&guard) {
                return Ok(false);
            }
            let mut op = PagerOp::begin(&mut guard);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                free_term_in(&mut op, space, id, self.tree(space), self.array(space))
            }))
            .unwrap_or_else(|_| {
                Err(GStoreError::Database(
                    "freeing a dictionary id panicked and was rolled back".into(),
                ))
            });
            match outcome {
                Ok(freed) => {
                    if let Err(e) = op.commit() {
                        return Err(fail_shared_pager(&guard, e));
                    }
                    if freed {
                        self.reload_roots(&guard, space);
                        // An id and a key changed meaning: the term and key
                        // caches are emptied. The epoch moves under the write
                        // lock, so every read of the old pages took the old
                        // epoch.
                        self.cache_epoch.fetch_add(1, Ordering::AcqRel);
                        self.generation.fetch_add(1, Ordering::AcqRel);
                    }
                    freed
                }
                Err(e) => {
                    drop(op); // rolls the pages and the header back
                    return Err(e);
                }
            }
        };
        Ok(freed)
    }

    /// One cache probe per id; the misses are read run by run in id order
    /// and cached.
    fn resolve_sorted(&self, space: Space, ids: &[u32]) -> Result<Vec<Option<Arc<str>>>> {
        let epoch = self.epoch();
        let first = space.first_id();
        let mut out: Vec<Option<Arc<str>>> = Vec::with_capacity(ids.len());
        // (position in `ids`, array key) of each miss, ascending.
        let mut missing: Vec<(usize, u32)> = Vec::new();
        let mut arr = None;
        for (i, &id) in ids.iter().enumerate() {
            let hit = self.terms.get_at(space, id, epoch);
            if hit.is_none() {
                if let Some((a, key)) = self.slot(space, id) {
                    arr = Some(a);
                    missing.push((i, key));
                }
            }
            out.push(hit);
        }
        if let (Some(arr), false) = (arr, missing.is_empty()) {
            let keys: Vec<u32> = missing.iter().map(|&(_, k)| k).collect();
            let mut at = missing.iter().peekable();
            let pager = self.pager();
            self.read_keys(&pager, arr, first, &keys, &mut |id, s| {
                while let Some(&&(i, k)) = at.peek() {
                    at.next();
                    if first + k == id {
                        out[i] = Some(Arc::clone(&s));
                        break;
                    }
                }
                self.terms.insert_at(space, id, s, epoch);
            })?;
        }
        Ok(out)
    }

    fn prefetch(&self, space: Space, ids: &[u32]) -> Result<()> {
        let epoch = self.epoch();
        let first = space.first_id();
        let mut missing: Vec<u32> = Vec::new();
        let mut arr = None;
        for &id in ids {
            let Some((a, key)) = self.slot(space, id) else {
                continue;
            };
            arr = Some(a);
            if !self.terms.contains_at(space, id, epoch) {
                missing.push(key);
            }
        }
        let (Some(arr), false) = (arr, missing.is_empty()) else {
            return Ok(());
        };
        let pager = self.pager();
        self.read_keys(&pager, arr, first, &missing, &mut |id, s| {
            self.terms.insert_at(space, id, s, epoch)
        })
    }

    fn for_each(
        &self,
        space: Space,
        from: u32,
        f: &mut dyn FnMut(u32, &str) -> ControlFlow<()>,
    ) -> Result<()> {
        let first = space.first_id();
        let end = self.allocated(space) as u32;
        let start = from.saturating_sub(first);
        let Some((arr, _)) = self.slot(space, first + start) else {
            return Ok(());
        };
        let pager = self.pager();
        arr.for_each_range(&pager, start, end, |k, v| match std::str::from_utf8(v) {
            Ok(s) => f(first + k, s),
            Err(_) => f(first + k, &String::from_utf8_lossy(v)),
        })
    }

    /// Live terms: the allocated ids minus the free ones.
    fn count(&self, space: Space) -> usize {
        self.allocated(space).saturating_sub(self.free_count(space))
    }

    fn id_limit(&self, space: Space) -> u32 {
        space.first_id() + self.allocated(space) as u32
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The `key_*` figures cover the known-key and the absent-key caches
    /// together (the string → id budget); the counters are those of the
    /// term and key caches — one hit or miss per look-up — with the
    /// absent-key cache's evictions.
    fn cache_stats(&self) -> CacheStats {
        let (th, tm, te, ti) = self.terms.cache().counters();
        let (kh, km, ke, ki) = self.keys.counters();
        let (_, _, ae, _) = self.absent.counters();
        CacheStats {
            term_entries: self.terms.cache().len(),
            term_bytes: self.terms.cache().bytes(),
            term_budget: self.terms.cache().budget(),
            key_entries: self.keys.len() + self.absent.len(),
            key_bytes: self.keys.bytes() + self.absent.bytes(),
            key_budget: self.keys.budget() + self.absent.budget(),
            hits: th + kh,
            misses: tm + km,
            evictions: te + ke + ae,
            invalidations: ti.max(ki),
        }
    }
}

impl std::fmt::Debug for DiskDict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskDict")
            .field("entity_count", &self.count(Space::Entity))
            .field("literal_count", &self.count(Space::Literal))
            .field("pred_count", &self.count(Space::Predicate))
            .field("resident_strings", &self.terms.cache().len())
            .field("resident_bytes", &self.terms.cache().bytes())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::Dictionary;
    use crate::kvstore::DiskStore;
    use crate::model::id::LITERAL_FIRST_ID;
    use crate::model::Term;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "gstore_disk_dict_{name}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    fn store(name: &str, n: u32) -> (std::path::PathBuf, DiskStore) {
        let path = tmp(name);
        let mut content = String::new();
        for i in 0..n {
            content.push_str(&format!(
                "<http://ex/s{i}> <http://ex/p{}> \"literal number {i}\" .\n",
                i % 5
            ));
        }
        let ds = DiskStore::build_str(&path, 64, &content).unwrap();
        (path, ds)
    }

    #[test]
    fn every_id_round_trips_and_matches_the_eager_load() {
        let (path, ds) = store("roundtrip", 500);
        let dd = DiskDict::open_shared(ds.shared_pager()).unwrap();
        let lazy = Dictionary::from_backing(Arc::new(dd));
        let eager = ds.dictionary().unwrap();
        for space in Space::ALL {
            assert_eq!(lazy.id_limit(space), eager.id_limit(space));
            for id in space.first_id()..lazy.id_limit(space) {
                let t = lazy.resolve(space, id).unwrap();
                assert_eq!(Some(&*t), eager.resolve(space, id).as_deref());
                assert_eq!(lazy.id_of(space, &t), Some(id), "{space:?} {id}");
            }
            // Past the end: nothing, and no error.
            assert_eq!(lazy.try_resolve(space, lazy.id_limit(space)).unwrap(), None);
        }
        assert_eq!(
            lazy.term_id(&Term::plain_literal("literal number 7")),
            eager.term_id(&Term::plain_literal("literal number 7"))
        );
        assert_eq!(lazy.entity_id("<http://ex/none>"), None);
        // A backed dictionary materializes into an equal in-memory one.
        let m = lazy.materialize().unwrap();
        assert_eq!(
            bincode::serialize(&m).unwrap(),
            bincode::serialize(&eager).unwrap()
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn prefetch_reads_runs_into_the_cache() {
        let (path, ds) = store("prefetch", 300);
        let dd = Arc::new(DiskDict::open_shared(ds.shared_pager()).unwrap());
        let ids: Vec<u32> = vec![0, 1, 2, 40, 41, 299, 7000];
        dd.prefetch(Space::Entity, &ids).unwrap();
        let st = dd.cache_stats();
        assert_eq!(st.term_entries, 6, "the six valid ids, nothing else");
        let before = dd.cache_stats().misses;
        for &id in &ids[..6] {
            assert!(dd.resolve(Space::Entity, id).unwrap().is_some());
        }
        assert_eq!(dd.cache_stats().misses, before, "prefetched ids hit");
        // Literal ids are public ids.
        let lit = LITERAL_FIRST_ID + 5;
        dd.prefetch(Space::Literal, &[lit]).unwrap();
        assert_eq!(
            dd.resolve(Space::Literal, lit).unwrap().as_deref(),
            Some("\"literal number 5\"")
        );
        std::fs::remove_file(&path).ok();
    }

    /// An uncached read answers what `resolve` answers, in every space and
    /// past the end, from the cache when it holds the term, and adds
    /// nothing to it; so does the dictionary front end's uncached path.
    #[test]
    fn an_uncached_read_answers_as_resolve_and_caches_nothing() {
        let (path, ds) = store("uncached", 300);
        let dd = Arc::new(DiskDict::open_shared(ds.shared_pager()).unwrap());
        let eager = ds.dictionary().unwrap();
        for space in Space::ALL {
            for id in space.first_id()..=dd.id_limit(space) {
                let got = dd.resolve_uncached(space, id).unwrap();
                assert_eq!(
                    got.as_deref(),
                    eager.resolve(space, id).as_deref(),
                    "{space:?} {id}"
                );
            }
        }
        assert_eq!(dd.cache_stats().term_entries, 0, "nothing was cached");
        // A cached term is served from the cache (a hit), and stays cached.
        let s = dd.resolve(Space::Entity, 7).unwrap();
        let hits = dd.cache_stats().hits;
        assert_eq!(dd.resolve_uncached(Space::Entity, 7).unwrap(), s);
        assert_eq!(dd.cache_stats().hits, hits + 1);
        assert_eq!(dd.cache_stats().term_entries, 1);
        // The dictionary's uncached term and predicate reads.
        let lazy = Dictionary::from_backing(dd.clone());
        let lit = LITERAL_FIRST_ID + 5;
        assert_eq!(
            lazy.term_uncached(lit).as_deref(),
            eager.term(lit).as_deref()
        );
        assert_eq!(lazy.term_uncached(8).as_deref(), eager.term(8).as_deref());
        assert_eq!(lazy.pred_uncached(3).as_deref(), eager.pred(3).as_deref());
        assert_eq!(lazy.pred_uncached(crate::model::id::INVALID_PRED_ID), None);
        assert_eq!(
            lazy.term_uncached(crate::model::id::INVALID_ENTITY_LITERAL_ID),
            None
        );
        assert_eq!(dd.cache_stats().term_entries, 1, "still only the one");
        assert_eq!(eager.pred_uncached(3).as_deref(), eager.pred(3).as_deref());
        // Many ids at once: the terms of those that have one, in order, from
        // a backend, the default of its trait and an in-memory dictionary.
        for space in Space::ALL {
            let first = space.first_id();
            let limit = dd.id_limit(space);
            let ids: Vec<u32> = (first..limit + 3)
                .filter(|id| id % 7 != 2)
                .chain([limit + 40_000, u32::MAX])
                .collect();
            let want: Vec<(u32, String)> = ids
                .iter()
                .filter_map(|&id| Some((id, eager.resolve(space, id)?.to_string())))
                .collect();
            type Visit<'v> = &'v mut dyn FnMut(u32, &str);
            let seen = |visit: &dyn Fn(Visit<'_>)| {
                let mut got = Vec::new();
                visit(&mut |id, key| got.push((id, key.to_string())));
                got
            };
            let direct = seen(&|f| dd.visit_sorted(space, &ids, f).unwrap());
            assert_eq!(direct, want, "{space:?}");
            let default = seen(&|f| OnlyRequired(&dd).visit_sorted(space, &ids, f).unwrap());
            assert_eq!(default, want, "{space:?}");
            assert_eq!(seen(&|f| lazy.visit_sorted(space, &ids, f)), want);
            assert_eq!(seen(&|f| eager.visit_sorted(space, &ids, f)), want);
        }
        assert_eq!(dd.cache_stats().term_entries, 1, "still only the one");
        drop(lazy);
        std::fs::remove_file(&path).ok();
    }

    /// A backend with the trait's defaults.
    #[derive(Debug)]
    struct OnlyRequired<'a>(&'a DiskDict);

    impl DiskTermSource for OnlyRequired<'_> {
        fn resolve(&self, space: Space, id: u32) -> Result<Option<Arc<str>>> {
            self.0.resolve(space, id)
        }
        fn resolve_uncached(&self, space: Space, id: u32) -> Result<Option<Arc<str>>> {
            self.0.resolve_uncached(space, id)
        }
        fn lookup(&self, space: Space, key: &str) -> Result<Option<u32>> {
            self.0.lookup(space, key)
        }
        fn for_each(
            &self,
            space: Space,
            from: u32,
            f: &mut dyn FnMut(u32, &str) -> ControlFlow<()>,
        ) -> Result<()> {
            self.0.for_each(space, from, f)
        }
        fn count(&self, space: Space) -> usize {
            self.0.count(space)
        }
        fn id_limit(&self, space: Space) -> u32 {
            self.0.id_limit(space)
        }
    }

    #[test]
    fn caches_stay_within_a_small_budget() {
        let (path, ds) = store("budget", 2000);
        let dd = Arc::new(
            DiskDict::open_shared(ds.shared_pager())
                .unwrap()
                .with_cache_budgets(16 << 10, 16 << 10),
        );
        for round in 0..3 {
            for id in 0..2000 {
                let s = dd.resolve(Space::Entity, id).unwrap().unwrap();
                assert_eq!(&*s, format!("<http://ex/s{id}>"));
                let key = format!("\"literal number {id}\"");
                assert_eq!(
                    dd.lookup(Space::Literal, &key).unwrap(),
                    Some(LITERAL_FIRST_ID + id),
                    "round {round}"
                );
                let st = dd.cache_stats();
                assert!(st.term_bytes <= st.term_budget);
                assert!(st.key_bytes <= st.key_budget);
            }
        }
        assert!(dd.cache_stats().evictions > 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_read_only_backend_refuses_writes() {
        let (path, ds) = store("readonly", 10);
        let mut d = ds.lazy_dictionary();
        assert!(d.try_intern_entity("<http://ex/new>").is_err());
        assert_eq!(
            d.try_intern_entity("<http://ex/s1>").unwrap(),
            d.entity_id("<http://ex/s1>").unwrap(),
            "an existing term answers its id"
        );
        let scope = crate::store::read_scope::ReadScope::enter();
        assert_eq!(d.free_entity("<http://ex/s1>"), None);
        assert!(scope.take_error().is_some(), "a refused free is reported");
        std::fs::remove_file(&path).ok();
    }

    fn wal(path: &std::path::Path) -> std::path::PathBuf {
        Pager::wal_path(path)
    }

    #[test]
    fn a_writable_backend_interns_through_the_shared_pager() {
        let (path, mut ds) = store("intern", 10);
        let (e0, l0, p0) = (ds.entity_num(), ds.literal_num(), ds.predicate_num());
        let dd = Arc::new(DiskDict::open_shared(ds.shared_pager()).unwrap().writable());
        let mut d = Dictionary::from_backing(dd.clone());
        let g0 = d.generation();

        // An existing key answers its id and writes nothing.
        let s1 = d.try_intern_entity("<http://ex/s1>").unwrap();
        assert_eq!(Some(s1), d.entity_id("<http://ex/s1>"));
        assert_eq!(d.generation(), g0);

        // New terms take the next id of their space and are readable at once
        // (cached in place), and the generation moves.
        let e = d.try_intern_entity("<http://ex/new>").unwrap();
        let l = d.try_intern_literal("\"fresh\"").unwrap();
        let p = d.try_intern_predicate("<http://ex/pnew>").unwrap();
        assert_eq!(e as usize, e0);
        assert_eq!(l as usize, LITERAL_FIRST_ID as usize + l0);
        assert_eq!(p as usize, p0);
        assert_ne!(d.generation(), g0);
        assert_eq!(d.term(e).as_deref(), Some("<http://ex/new>"));
        assert_eq!(d.term(l).as_deref(), Some("\"fresh\""));
        assert_eq!(d.pred(p).as_deref(), Some("<http://ex/pnew>"));
        assert_eq!(d.entity_num(), e0 + 1);
        assert_eq!(
            dd.cache_stats().invalidations,
            0,
            "caches kept, not emptied"
        );

        // The store sees the header's counts: its own next intern does not
        // reuse the id, and its lazy dictionary is rebuilt to include them.
        assert_eq!(ds.entity_num(), e0 + 1);
        let mine = ds.intern_entity("<http://ex/by-store>").unwrap();
        assert_eq!(mine as usize, e0 + 1, "no id handed out twice");
        assert_eq!(
            dd.lookup(Space::Entity, "<http://ex/by-store>").unwrap(),
            Some(mine)
        );
        let lazy = ds.lazy_dictionary();
        assert_eq!(lazy.term(e).as_deref(), Some("<http://ex/new>"));
        assert_eq!(lazy.term(mine).as_deref(), Some("<http://ex/by-store>"));

        // Durable with the store's commit; an explicit flush keeps the counts.
        ds.flush().unwrap();
        drop((d, dd, lazy, ds));
        let ds = DiskStore::open(&path, 64).unwrap();
        assert_eq!(ds.entity_num(), e0 + 2);
        assert_eq!((ds.literal_num(), ds.predicate_num()), (l0 + 1, p0 + 1));
        let eager = ds.dictionary().unwrap();
        assert_eq!(eager.entity_id("<http://ex/new>"), Some(e));
        assert_eq!(eager.literal_id("\"fresh\""), Some(l));
        assert_eq!(eager.predicate_id("<http://ex/pnew>"), Some(p));
        drop(ds);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(wal(&path)).ok();
    }

    /// Removes a test's store file and its log when dropped, also when the
    /// test fails (declare it before the store, so it is dropped last).
    struct Files(std::path::PathBuf);

    impl Drop for Files {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
            std::fs::remove_file(wal(&self.0)).ok();
        }
    }

    /// A writable backend over a fresh store with a free-id list holding
    /// the entities `<x>`, `<keep>` and `<other>` (ids 0, 1, 2), and the
    /// guard of its files.
    fn reclaiming(name: &str) -> (Files, DiskStore, Arc<DiskDict>) {
        let files = Files(tmp(name));
        let _ = std::fs::remove_file(&files.0);
        let _ = std::fs::remove_file(wal(&files.0));
        let mut ds = DiskStore::open_with(&files.0, 64, true).unwrap();
        ds.insert_keys("<x>", "<p>", "<keep>", false).unwrap();
        ds.insert_keys("<other>", "<p>", "<keep>", false).unwrap();
        ds.flush().unwrap();
        let dd = DiskDict::open_shared(ds.shared_pager()).unwrap().writable();
        (files, ds, Arc::new(dd))
    }

    /// A hook that parks the first read reaching it: it reports `parked`,
    /// then waits for `go`. Every later read passes.
    fn park_first_read(
        dd: &mut DiskDict,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let once = std::sync::Mutex::new(Some((parked_tx, go_rx)));
        dd.read_hook = Some(Arc::new(move || {
            let taken = once.lock().unwrap().take();
            if let Some((parked, go)) = taken {
                parked.send(()).unwrap();
                go.recv().unwrap();
            }
        }));
        (parked_rx, go_tx)
    }

    /// Review disk#6 (conc#12, db#20): a read that fetched `id → string`
    /// before a free of `id` cached it after the free, once another reader
    /// had moved the cache to the new generation — and the new term that
    /// took the freed id then resolved to the old string (the cache keeps
    /// the first value of a key). The interleaving is forced with the test
    /// hook: the read parks between the page read and the cache insert.
    #[test]
    fn a_term_read_before_a_free_is_not_cached_after_it() {
        let (_files, ds, dd) = reclaiming("race_terms");
        let x = dd.lookup(Space::Entity, "<x>").unwrap().unwrap();
        let other = dd.lookup(Space::Entity, "<other>").unwrap().unwrap();
        let mut dd = Arc::into_inner(dd).unwrap();
        let (parked, go) = park_first_read(&mut dd);
        let dd = Arc::new(dd);
        let reader = {
            let dd = Arc::clone(&dd);
            std::thread::spawn(move || dd.resolve(Space::Entity, x).unwrap())
        };
        parked.recv().unwrap(); // the reader read "<x>" and is parked
        assert!(dd.free(Space::Entity, x).unwrap());
        // Another reader adopts the new cache generation.
        assert!(dd.resolve(Space::Entity, other).unwrap().is_some());
        go.send(()).unwrap();
        assert_eq!(reader.join().unwrap().as_deref(), Some("<x>"));
        // The freed id is reused, lowest first.
        assert_eq!(dd.intern(Space::Entity, "<new>").unwrap(), x);
        assert_eq!(
            dd.resolve(Space::Entity, x).unwrap().as_deref(),
            Some("<new>"),
            "the reused id resolves to its new term"
        );
        drop((dd, ds));
    }

    /// The `key → id` direction of the same race: a stale `<x> → id` cached
    /// after the free made `intern("<x>")` answer the freed id without
    /// writing the term, and the next new term took that id too — two terms,
    /// one id.
    #[test]
    fn a_key_read_before_a_free_is_not_cached_after_it() {
        let (_files, ds, dd) = reclaiming("race_keys");
        let x = dd.lookup(Space::Entity, "<x>").unwrap().unwrap();
        let other = dd.lookup(Space::Entity, "<other>").unwrap().unwrap();
        // A fresh backend: nothing cached yet, so the reader reads the tree.
        let mut dd = DiskDict::open_shared(ds.shared_pager()).unwrap().writable();
        let (parked, go) = park_first_read(&mut dd);
        let dd = Arc::new(dd);
        let reader = {
            let dd = Arc::clone(&dd);
            std::thread::spawn(move || dd.lookup(Space::Entity, "<x>").unwrap())
        };
        parked.recv().unwrap(); // the reader read `<x> → x` and is parked
        assert!(dd.free(Space::Entity, x).unwrap());
        // Another reader adopts the new generation of the key cache.
        assert_eq!(dd.lookup(Space::Entity, "<other>").unwrap(), Some(other));
        go.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), Some(x));
        let again = dd.intern(Space::Entity, "<x>").unwrap();
        let fresh = dd.intern(Space::Entity, "<y>").unwrap();
        assert_ne!(again, fresh, "two terms were given one id");
        assert_eq!(
            dd.resolve(Space::Entity, again).unwrap().as_deref(),
            Some("<x>")
        );
        assert_eq!(
            dd.resolve(Space::Entity, fresh).unwrap().as_deref(),
            Some("<y>")
        );
        assert_eq!(dd.lookup(Space::Entity, "<x>").unwrap(), Some(again));
        drop((dd, ds));
    }

    /// Many texts at once: each id that has one, whatever the order and the number
    /// of the ids, but none that is known not to pass; from the cache and the
    /// pages, before and after the texts were seen.
    #[test]
    fn texts_are_handed_out_once_each_unless_they_are_known_not_to_pass() {
        let (path, ds) = store("visit_texts", 900);
        let eager = ds.dictionary().unwrap();
        let part = |part: &str| TextSieve::part(part, false, false, false).unwrap();
        for cached in [true, false] {
            let dd = DiskDict::open_shared(ds.shared_pager()).unwrap();
            let lazy = Dictionary::from_backing(Arc::new(dd));
            let marks = || lazy.text_marks().unwrap();
            // Of both spaces, in no order, some twice, some without a term.
            let ids: Vec<u32> = (0..1400u32)
                .map(|i| i * 611 % 1000)
                .map(|i| if i % 3 == 0 { i } else { LITERAL_FIRST_ID + i })
                .collect();
            let term = |id: u32| eager.term(id).map(|t| t.to_string());
            for (time, needle, most) in [
                (0, None, 1400),
                (1, Some("number 7"), 1400),
                (2, Some("number 7"), 400),
                (3, Some("number 12"), 400),
                (4, Some("s8"), 400),
                (5, None, 1400),
            ] {
                let sieve = needle.map(part);
                let mut got = vec![None; ids.len()];
                let dismissed = |id: u32| {
                    let mark = marks().get(Space::of_id(id), id);
                    let sieve = sieve.as_ref();
                    mark.is_some_and(|mark| sieve.is_some_and(|s| !s.admits(mark)))
                };
                let known = ids.iter().filter(|&&id| dismissed(id)).count();
                let spared = lazy.visit_texts(&ids, sieve.as_ref(), cached, &mut |i, key| {
                    assert_eq!(got[i].replace(key.to_owned()), None, "{i} twice");
                });
                assert_eq!(spared, known, "{time}: by the marks from before");
                assert_eq!(spared > 0, time > 1 && time < 5, "{time}: {spared}");
                for (&id, got) in ids.iter().zip(&got) {
                    let want = term(id);
                    if got.is_none() {
                        let passes = |t: &String| needle.is_none_or(|n| t.contains(n));
                        assert!(!want.is_some_and(|t| passes(&t)), "{time}: {id}");
                    } else {
                        assert_eq!(*got, want, "{time}: {id}");
                    }
                }
                let found = got.iter().flatten().count();
                assert!(found > 0 && found <= most, "{time}: {found}");
                let known = marks().get(Space::of_id(ids[1]), ids[1]);
                assert_eq!(known.is_some(), time > 0, "marks are for sieves");
                // One at a time.
                if let Some(sieve) = &sieve {
                    let (admitted, mut in_a_row) = (std::cell::Cell::new(0), 0);
                    for &id in &ids[..200] {
                        let known = marks().get(Space::of_id(id), id);
                        let got = lazy.term_passing(id, sieve, &admitted);
                        let got = got.map(|t| t.to_string());
                        match known.map(|mark| sieve.admits(mark)) {
                            Some(true) => in_a_row += 1,
                            Some(false) => in_a_row = 0,
                            None => {}
                        }
                        assert_eq!(admitted.get(), in_a_row, "{time}: {id}");
                        let passes = known.is_none_or(|mark| sieve.admits(mark));
                        assert_eq!(got, term(id).filter(|_| passes), "{time}: {id}");
                    }
                }
            }
            let entries = lazy.cache_stats().term_entries;
            assert_eq!(cached, entries > 800, "{entries} strings");
        }
        // A backend that knows of no marks, and a dictionary in memory.
        let dd = DiskDict::open_shared(ds.shared_pager()).unwrap();
        let ids = [
            LITERAL_FIRST_ID + 3,
            LITERAL_FIRST_ID + 5000,
            LITERAL_FIRST_ID,
        ];
        let want = [(0, eager.term(ids[0])), (2, eager.term(ids[2]))].map(|(i, t)| {
            let term = t.unwrap().to_string();
            (i, term)
        });
        for cached in [true, false] {
            let mut got = Vec::new();
            let sieve = part("nowhere");
            let f = &mut |i, key: &str| got.push((i, key.to_owned()));
            let default = OnlyRequired(&dd);
            default
                .visit_texts(Space::Literal, &ids, Some(&sieve), cached, f)
                .unwrap();
            eager.visit_texts(&ids, Some(&sieve), cached, f);
            assert_eq!(got, [want.clone(), want.clone()].concat());
            assert!(default.text_marks().is_none() && eager.text_marks().is_none());
        }
        drop((dd, ds));
        std::fs::remove_file(&path).ok();
    }

    /// The string of a text that the sieve is not for is cached if its mark took
    /// the entry of another's, which may come back for it, and only then: who takes
    /// the marks from whom in turn finds the strings in the cache.
    #[test]
    fn a_string_is_cached_when_others_want_the_place_of_its_mark() {
        let (path, ds) = store("marks_taken", 200);
        let dd = DiskDict::open_shared(ds.shared_pager()).unwrap();
        let marks = dd.text_marks().unwrap();
        let sieve = TextSieve::part("nowhere at all", false, false, false).unwrap();
        let ids: Vec<u32> = (0..60).collect();
        // The literals whose marks have the entries of the first entities.
        let last = LITERAL_FIRST_ID + marks.len() as u32 - 1;
        let take = |n: u32| {
            for id in 0..n {
                marks.set(Space::Literal, last - id, Mark::of_key("\"other\""));
            }
        };
        let visit = || {
            let none = &mut |_, key: &str| panic!("{key} passes");
            let spared = dd.visit_texts(Space::Entity, &ids, Some(&sieve), true, none);
            let stats = dd.cache_stats();
            (spared.unwrap(), stats.term_entries, stats.misses)
        };
        take(20);
        assert_eq!(visit(), (0, 20, 60));
        // Each has its mark now.
        assert_eq!(visit(), (60, 20, 60));
        take(60);
        assert_eq!(visit(), (0, 60, 60 + 40));
        // However often they are taken from now on, no page is read.
        for _ in 0..3 {
            take(60);
            assert_eq!(visit(), (0, 60, 60 + 40));
        }
        drop((dd, ds));
        std::fs::remove_file(&path).ok();
    }

    /// A strings' budget is that of the strings and their marks together, and a
    /// small one is for strings alone.
    #[test]
    fn the_marks_are_part_of_the_strings_budget() {
        let (path, ds) = store("marks_budget", 5);
        let dd = || DiskDict::open_shared(ds.shared_pager()).unwrap();
        let mib = 1 << 20;
        for (strings, marks) in [(64 * mib, 8 * mib), (40 * mib, 4 * mib), (3 * mib, 0)] {
            let dd = dd().with_cache_budgets(strings, mib);
            let table = dd.text_marks().map_or(0, |m| m.len() * 8);
            assert_eq!(table, marks);
            assert_eq!(dd.cache_stats().term_budget, strings - marks);
        }
        let default = dd().cache_stats().term_budget;
        assert_eq!(default, DEFAULT_TERM_CACHE_BYTES / 8 * 7);
        drop(ds);
        std::fs::remove_file(&path).ok();
    }

    /// A mark noted of a text that was read before its id was freed is not that of
    /// the term that has the id now.
    #[test]
    fn marks_are_of_one_epoch() {
        let (_files, ds, dd) = reclaiming("marks_epoch");
        let x = dd.lookup(Space::Entity, "<x>").unwrap().unwrap();
        let sieve = |part: &str| TextSieve::part(part, true, true, false).unwrap();
        let texts = |part: &str| {
            let mut got = Vec::new();
            let f = &mut |_, key: &str| got.push(key.to_owned());
            dd.visit_texts(Space::Entity, &[x], Some(&sieve(part)), true, f)
                .unwrap();
            got
        };
        // An intern changes no text: the marks stay.
        let old = dd.text_marks().unwrap();
        assert_eq!(texts("x"), ["<x>"]);
        dd.intern(Space::Entity, "<another>").unwrap();
        assert!(Arc::ptr_eq(&old, &dd.text_marks().unwrap()));
        let mark = old.get(Space::Entity, x).unwrap();
        assert!(sieve("x").admits(mark) && !sieve("new").admits(mark));
        assert_eq!(texts("new"), [""; 0]);
        // A free gives the id to another term.
        assert!(dd.free(Space::Entity, x).unwrap());
        assert_eq!(dd.intern(Space::Entity, "<new>").unwrap(), x);
        old.set(Space::Entity, x, mark);
        assert_eq!(texts("new"), ["<new>"]);
        assert_eq!(texts("x"), [""; 0]);
        let new = dd.text_marks().unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        // Who took the epoch before the free is given no marks.
        assert!(dd.marks_at(dd.epoch() - 1).is_none());
        drop((dd, ds));
    }

    #[test]
    fn a_failed_intern_leaves_no_trace() {
        let (path, ds) = store("intern_fail", 5);
        let dd = DiskDict::open_shared(ds.shared_pager()).unwrap().writable();
        let before = (dd.counts(), dd.generation());
        // Longer than a B+ tree key may be: the whole operation rolls back
        // (the id2entity slot it wrote first included).
        let huge = format!("<http://ex/{}>", "x".repeat(64 * 1024));
        assert!(dd.intern(Space::Entity, &huge).is_err());
        assert_eq!((dd.counts(), dd.generation()), before);
        assert_eq!(ds.entity_num(), before.0 .0);
        assert_eq!(dd.resolve(Space::Entity, before.0 .0 as u32).unwrap(), None);
        // The next term takes the id the failed one would have had.
        let id = dd.intern(Space::Entity, "<http://ex/ok>").unwrap();
        assert_eq!(id as usize, before.0 .0);
        drop((dd, ds));
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(wal(&path)).ok();
    }

    /// A backend whose tree reads are counted (the test hook runs once per
    /// look-up that read the pages).
    fn counting_reads(dd: DiskDict) -> (Arc<DiskDict>, Arc<AtomicUsize>) {
        let mut dd = dd;
        let reads = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&reads);
        dd.read_hook = Some(Arc::new(move || {
            r.fetch_add(1, Ordering::SeqCst);
        }));
        (Arc::new(dd), reads)
    }

    /// A key the trees do not hold is read from the pages once; later
    /// look-ups are answered from the absent-key cache while no page
    /// changes. A term written since by another path sharing the pager —
    /// here the store's own intern, which this backend's caches never see —
    /// is found, and so is the absence after a rolled-back operation.
    #[test]
    fn an_absent_key_is_cached_until_a_page_changes() {
        let (_files, mut ds, dd) = reclaiming("absent");
        let (dd, reads) = counting_reads(Arc::into_inner(dd).unwrap());
        let key = "<http://ex/later>";
        assert_eq!(dd.lookup(Space::Entity, key).unwrap(), None);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        for _ in 0..3 {
            assert_eq!(dd.lookup(Space::Entity, key).unwrap(), None);
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1, "answered from the cache");
        assert_eq!(dd.absent_key_counters().0, 3, "three hits");
        // The absent-key cache counts toward the string → id budget.
        let st = dd.cache_stats();
        assert_eq!(st.key_entries, 1);
        assert!(st.key_bytes > 0 && st.key_bytes <= st.key_budget);

        // A rolled-back operation (an over-long key, after the intern's own
        // read of the tree) moves the write generation: the next look-up
        // reads the pages again.
        let huge = format!("<http://ex/{}>", "x".repeat(64 * 1024));
        assert!(dd.intern(Space::Entity, &huge).is_err());
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(dd.lookup(Space::Entity, key).unwrap(), None);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            3,
            "read again after the rollback"
        );
        assert_eq!(dd.lookup(Space::Entity, key).unwrap(), None);
        assert_eq!(reads.load(Ordering::SeqCst), 3);

        // Written behind the backend's back: found at once.
        let id = ds.intern_entity(key).unwrap();
        assert_eq!(dd.lookup(Space::Entity, key).unwrap(), Some(id));
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        drop((dd, ds));
    }

    /// The write generation an absent key is cached at is the one of the
    /// pages it was read from, not a later one: a look-up that read "absent"
    /// and is parked while the term is written must not cache the absence
    /// for the pages that hold the term.
    #[test]
    fn an_absence_read_before_a_write_is_not_cached_after_it() {
        let (_files, mut ds, _) = reclaiming("absent_race");
        let mut dd = DiskDict::open_shared(ds.shared_pager()).unwrap().writable();
        let (parked, go) = park_first_read(&mut dd);
        let dd = Arc::new(dd);
        let key = "<http://ex/racing>";
        let reader = {
            let dd = Arc::clone(&dd);
            std::thread::spawn(move || dd.lookup(Space::Entity, key).unwrap())
        };
        parked.recv().unwrap(); // the reader found no `key` and is parked
        let id = ds.intern_entity(key).unwrap();
        go.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), None, "absent when it was read");
        assert_eq!(dd.lookup(Space::Entity, key).unwrap(), Some(id));
        drop((dd, ds));
    }

    /// Review of round 1: interning neither probes nor fills the absent-key
    /// cache — its own page writes would empty it, so that work was wasted
    /// on every new term.
    #[test]
    fn interning_leaves_the_absent_key_cache_alone() {
        let (_files, _ds, dd) = reclaiming("absent_intern");
        for i in 0..5 {
            dd.intern(Space::Entity, &format!("<http://ex/new{i}>"))
                .unwrap();
            dd.intern(Space::Literal, &format!("\"new {i}\"")).unwrap();
        }
        dd.intern(Space::Entity, "<x>").unwrap();
        assert_eq!(dd.absent_key_counters(), (0, 0, 0, 0));
        assert_eq!(dd.absent.len(), 0);
        // A query's look-up does use it.
        assert_eq!(dd.lookup(Space::Literal, "\"computed\"").unwrap(), None);
        assert_eq!(dd.absent.len(), 1);
        drop(dd);
    }

    /// Review (adversarial): readers look up keys while another backend on
    /// the same pager interns them one by one (so this backend's key cache
    /// never learns them from an intern of its own), each reader also
    /// caching the absence of the keys not interned yet. A key whose intern
    /// had returned before a look-up started is always found: no absence
    /// cached at an earlier write generation answers after the write.
    #[test]
    fn absences_cached_by_racing_readers_never_hide_an_interned_key() {
        use std::sync::atomic::AtomicU32;
        const KEYS: u32 = 300;
        let (_files, ds, reader) = reclaiming("absent_stress");
        let writer = DiskDict::open_shared(ds.shared_pager()).unwrap().writable();
        let key = |i: u32| format!("\"computed {i}\"");
        let done = AtomicU32::new(0);
        let (done, reader, key) = (&done, &reader, &key);
        let found = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..3u64)
                .map(|t| {
                    scope.spawn(move || {
                        let mut r = t.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                        let mut found = 0u32;
                        loop {
                            let d = done.load(Ordering::Acquire);
                            r ^= r << 13;
                            r ^= r >> 7;
                            r ^= r << 17;
                            // Mostly keys around the writer's position.
                            let i = (d + (r % 8) as u32).saturating_sub(4) % KEYS;
                            let got = reader.lookup(Space::Literal, &key(i)).unwrap();
                            if i < d {
                                assert!(got.is_some(), "key {i} interned before the look-up");
                                found += 1;
                            }
                            if d == KEYS {
                                return found;
                            }
                        }
                    })
                })
                .collect();
            for i in 0..KEYS {
                writer.intern(Space::Literal, &key(i)).unwrap();
                done.store(i + 1, Ordering::Release);
            }
            readers.into_iter().map(|h| h.join().unwrap()).sum::<u32>()
        });
        assert!(found > 0);
        // Every key is found now, and the absences cached on the way were
        // looked up and stored (not just refused) at some point.
        for i in 0..KEYS {
            assert!(reader.lookup(Space::Literal, &key(i)).unwrap().is_some());
        }
        let (hits, misses, _, _) = reader.absent_key_counters();
        assert!(hits + misses > 0);
        drop((writer, ds));
    }
}
