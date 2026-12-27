//! Bounded caches of an out-of-core dictionary (contract C4).
//!
//! An out-of-core dictionary reads `id → string` and `string → id` from disk.
//! Both directions are cached here, each within a **byte budget**:
//!
//! * [`TermCache`]: `(space, id) → Arc<str>`, 64 MiB by default;
//! * [`KeyCache`]: `(space, key) → id`, three quarters of the string → id
//!   budget (12 of 16 MiB by default);
//! * `AbsentKeyCache`: `(space, key)` known not to be interned, the other
//!   quarter (4 MiB by default).
//!
//! Each is split into 16 shards (one mutex each) and evicts with CLOCK (a
//! second chance for every entry used since the hand last passed). An entry
//! is charged its string's bytes plus a fixed overhead ([`ENTRY_OVERHEAD`]),
//! so the charged bytes bound what the cache keeps resident. The term and
//! key caches belong to one backend *generation* ([`DiskTermSource::generation`]
//! or the backend's own epoch): the first access under a new generation
//! empties them, since an id or a key may have changed meaning (an intern,
//! a free). The absent-key cache's generation is the write generation of
//! the pages it was filled from.
//!
//! ## Generations and racing reads
//! A reader that misses reads the backing store and then caches what it
//! read; a free may run in between. So a value is cached *at the generation
//! it was read under* ([`ClockCache::insert_at`]): every shard records the
//! generation its entries belong to, and an access first brings the shard to
//! the cache's newest generation (emptying it if it is older) under the
//! shard's lock. An insert carrying an older generation than the shard's is
//! dropped there, under the same lock, so a value read before a free can
//! never be cached after it — whatever order the free, the reader and the
//! readers that move the cache to the new generation run in (review disk#6,
//! conc#12, db#20). Generations passed to the `*_at` methods only grow.
//!
//! [`DiskTermSource::generation`]: super::DiskTermSource::generation

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::Space;
use crate::query::engine::FxBuildHasher;

/// Default byte budget of the `id → string` cache.
pub const DEFAULT_TERM_CACHE_BYTES: usize = 64 << 20;
/// Default byte budget of the `key → id` direction: the [`KeyCache`] and
/// the absent-key cache together (three quarters and one quarter).
pub const DEFAULT_KEY_CACHE_BYTES: usize = 16 << 20;

/// How an out-of-core dictionary divides its `key → id` budget: `(known
/// keys, absent keys)` — three quarters for the [`KeyCache`], one quarter
/// for the [`AbsentKeyCache`].
pub(crate) fn split_key_budget(key_bytes: usize) -> (usize, usize) {
    let absent = key_bytes / 4;
    (key_bytes - absent, absent)
}
/// Bytes charged per entry on top of its string: the `Arc` header (16), the
/// map bucket (16), the CLOCK slot (32) and the allocator's rounding.
pub const ENTRY_OVERHEAD: usize = 72;
/// Shards per cache.
const SHARDS: usize = 16;

/// Counters of an out-of-core dictionary's caches (see
/// [`Dictionary::cache_stats`](super::Dictionary::cache_stats)). For an
/// in-memory dictionary `term_entries` / `term_bytes` report its strings
/// (everything is resident) and the rest is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Id → string entries resident.
    pub term_entries: usize,
    /// Bytes charged to them (string bytes plus a fixed per-entry overhead).
    pub term_bytes: usize,
    /// The id → string cache's byte budget.
    pub term_budget: usize,
    /// Key → id entries resident: keys found and, out of core, keys
    /// remembered as absent.
    pub key_entries: usize,
    /// Bytes charged to them.
    pub key_bytes: usize,
    /// The key → id caches' byte budget (found and absent keys together).
    pub key_budget: usize,
    /// Look-ups answered from the id → string or the key → id cache.
    pub hits: u64,
    /// Look-ups those two caches did not answer: they read the backing
    /// store, or (out of core) found the key in the absent-key cache.
    pub misses: u64,
    /// Entries evicted to stay within a budget.
    pub evictions: u64,
    /// Times a generation change emptied the caches.
    pub invalidations: u64,
}

impl CacheStats {
    /// Bytes resident in both caches.
    pub fn resident_bytes(&self) -> usize {
        self.term_bytes + self.key_bytes
    }
}

/// One CLOCK slot.
struct Slot<K, V> {
    key: K,
    value: V,
    cost: u32,
    referenced: bool,
}

/// One shard: a map from key to ring position and the CLOCK ring.
struct Shard<K, V, S> {
    map: HashMap<K, usize, S>,
    ring: Vec<Option<Slot<K, V>>>,
    /// Empty ring positions, reused before the ring grows.
    holes: Vec<usize>,
    hand: usize,
    bytes: usize,
    /// The generation the entries belong to (see the module docs).
    generation: u64,
}

impl<K: Hash + Eq + Clone, V: Clone, S: BuildHasher + Default> Shard<K, V, S> {
    fn new() -> Shard<K, V, S> {
        Shard {
            map: HashMap::with_hasher(S::default()),
            ring: Vec::new(),
            holes: Vec::new(),
            hand: 0,
            bytes: 0,
            generation: 0,
        }
    }

    /// Drop every entry (the generation stays).
    fn clear(&mut self) {
        let generation = self.generation;
        *self = Shard::new();
        self.generation = generation;
    }

    /// Evict one entry by CLOCK, returning its cost; `None` if the shard is
    /// empty.
    fn evict_one(&mut self) -> Option<usize> {
        if self.map.is_empty() {
            return None;
        }
        loop {
            if self.hand >= self.ring.len() {
                self.hand = 0;
            }
            let pos = self.hand;
            self.hand += 1;
            match &mut self.ring[pos] {
                None => {}
                Some(slot) if slot.referenced => slot.referenced = false,
                Some(_) => {
                    let slot = self.ring[pos].take().expect("checked above");
                    self.map.remove(&slot.key);
                    self.bytes -= slot.cost as usize;
                    self.holes.push(pos);
                    return Some(slot.cost as usize);
                }
            }
        }
    }
}

/// A sharded, byte-bounded CLOCK cache. Values are cloned out (use cheap
/// clones: `Arc<str>`, ids). `S` hashes the keys (shard choice and the
/// shards' maps).
pub struct ClockCache<K, V, S = RandomState> {
    shards: Box<[Mutex<Shard<K, V, S>>]>,
    shard_budget: usize,
    hasher: S,
    generation: AtomicU64,
    entries: AtomicUsize,
    bytes: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    invalidations: AtomicU64,
}

impl<K: Hash + Eq + Clone, V: Clone, S: BuildHasher + Default> ClockCache<K, V, S> {
    /// A cache keeping at most `budget` charged bytes (split evenly between
    /// its shards; an entry larger than a shard's share is never cached).
    pub fn new(budget: usize) -> ClockCache<K, V, S> {
        ClockCache {
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::new())).collect(),
            shard_budget: budget / SHARDS,
            hasher: S::default(),
            generation: AtomicU64::new(0),
            entries: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
        }
    }

    /// The byte budget.
    pub fn budget(&self) -> usize {
        self.shard_budget * SHARDS
    }

    /// Lock shard `i`, brought to the cache's current generation: a shard
    /// whose entries belong to another generation is emptied first (under
    /// its lock, see the module docs).
    fn lock_shard(&self, i: usize) -> MutexGuard<'_, Shard<K, V, S>> {
        // A panic while a shard was locked leaves it consistent enough to
        // empty: recover by clearing it (it only holds copies).
        let mut g = match self.shards[i].lock() {
            Ok(g) => g,
            Err(poisoned) => {
                self.shards[i].clear_poison();
                let mut g = poisoned.into_inner();
                self.drop_entries(&mut g);
                g
            }
        };
        // Read under the shard's lock: a generation change stores the new
        // generation before it empties the shards, so an entry of an older
        // generation is never visible past this point.
        let current = self.generation.load(Ordering::Acquire);
        if g.generation != current {
            self.drop_entries(&mut g);
            g.generation = current;
        }
        g
    }

    /// Empty a locked shard, keeping the totals in step.
    fn drop_entries(&self, g: &mut Shard<K, V, S>) {
        self.entries.fetch_sub(g.map.len(), Ordering::Relaxed);
        self.bytes.fetch_sub(g.bytes, Ordering::Relaxed);
        g.clear();
    }

    fn shard<Q: Hash + ?Sized>(&self, key: &Q) -> MutexGuard<'_, Shard<K, V, S>> {
        self.lock_shard((self.hasher.hash_one(key) >> 40) as usize % SHARDS)
    }

    /// Bring every shard to the current generation (emptying the ones of
    /// another), so a generation change frees the memory at once.
    fn sync_all(&self) {
        for i in 0..SHARDS {
            drop(self.lock_shard(i));
        }
    }

    /// The generation the cache's entries belong to now.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Adopt `generation` if it is newer than the cache's (emptying it);
    /// an older one changes nothing. What the `*_at` methods do first.
    pub fn advance(&self, generation: u64) {
        // A plain load first: the common case (no change) writes nothing,
        // so concurrent readers do not contend on the counter's cache line.
        if self.generation.load(Ordering::Acquire) >= generation {
            return;
        }
        let previous = self.generation.fetch_max(generation, Ordering::AcqRel);
        if previous < generation {
            self.invalidations.fetch_add(1, Ordering::Relaxed);
            self.sync_all();
        }
    }

    /// Empty the cache if `generation` differs from the one its entries
    /// belong to (and adopt it, also when it is older). A cache whose
    /// readers race with changes of meaning uses the `*_at` methods instead
    /// (see the module docs).
    pub fn check_generation(&self, generation: u64) {
        if self.generation.swap(generation, Ordering::AcqRel) == generation {
            return;
        }
        self.invalidations.fetch_add(1, Ordering::Relaxed);
        self.sync_all();
    }

    /// Drop every entry.
    pub fn clear(&self) {
        for i in 0..SHARDS {
            let mut g = self.lock_shard(i);
            self.drop_entries(&mut g);
        }
    }

    /// Whether `key` is cached (neither marks it used nor counts as a hit or
    /// a miss).
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.shard(key).map.contains_key(key)
    }

    /// The cached value of `key` (marking it used).
    pub fn get<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let g = self.shard(key);
        self.lookup(g, key)
    }

    /// [`get`](Self::get) for a reader of `generation` (adopted first if
    /// newer): `None` when the cache has moved past it — what that reader
    /// may know is not what the cache holds.
    pub fn get_at<Q>(&self, key: &Q, generation: u64) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.advance(generation);
        let g = self.shard(key);
        if g.generation != generation {
            drop(g);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.lookup(g, key)
    }

    /// [`contains`](Self::contains) at `generation` (see
    /// [`get_at`](Self::get_at)).
    pub fn contains_at<Q>(&self, key: &Q, generation: u64) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.advance(generation);
        let g = self.shard(key);
        g.generation == generation && g.map.contains_key(key)
    }

    /// [`get_at`](Self::get_at) of many keys: `f` is given the number of each
    /// that is cached and its value, `missing` those of the others, neither in
    /// the order of the keys.
    ///
    /// Each look-up waits for memory twice or three times, and nothing else
    /// happens meanwhile. Those of a shard are done in groups here, under one
    /// lock: each first finds where the values are, then asks for the memory of
    /// all of them at once — `warm` reads from it — and copies them out. `f`
    /// runs with no lock held.
    pub fn get_many_at(
        &self,
        keys: &[K],
        generation: u64,
        warm: impl Fn(&V) -> u8,
        missing: &mut Vec<usize>,
        f: &mut dyn FnMut(usize, V),
    ) {
        /// Values that wait for memory together: about as many reads as a CPU
        /// has under way, twice.
        const GROUP: usize = 32;
        self.advance(generation);
        // The numbers of the keys by shard, and where each shard's end.
        let shard_of = |key: &K| (self.hasher.hash_one(key) >> 40) as usize % SHARDS;
        let shards: Vec<usize> = keys.iter().map(shard_of).collect();
        let mut ends = [0usize; SHARDS + 1];
        for &shard in &shards {
            ends[shard + 1] += 1;
        }
        for shard in 0..SHARDS {
            ends[shard + 1] += ends[shard];
        }
        // (Each is where its shard starts until the shard is filled in.)
        let mut order = vec![0usize; keys.len()];
        for (i, &shard) in shards.iter().enumerate() {
            let at = &mut ends[shard];
            order[*at] = i;
            *at += 1;
        }
        let missed = missing.len();
        let mut found: Vec<(usize, V)> = Vec::with_capacity(GROUP);
        let mut start = 0;
        for (shard, &end) in ends[..SHARDS].iter().enumerate() {
            for group in order[start..end].chunks(GROUP) {
                let mut g = self.lock_shard(shard);
                if g.generation != generation {
                    missing.extend_from_slice(group);
                    continue;
                }
                let mut at = [None; GROUP];
                for (at, &i) in at.iter_mut().zip(group) {
                    *at = g.map.get(&keys[i]).copied();
                }
                let mut read = 0;
                for &pos in at.iter().flatten() {
                    if let Some(slot) = &mut g.ring[pos] {
                        slot.referenced = true;
                        read ^= warm(&slot.value);
                    }
                }
                std::hint::black_box(read);
                for (&at, &i) in at.iter().zip(group) {
                    match at.and_then(|pos| g.ring[pos].as_ref()) {
                        Some(slot) => found.push((i, slot.value.clone())),
                        None => missing.push(i),
                    }
                }
                drop(g);
                for (i, value) in found.drain(..) {
                    f(i, value);
                }
            }
            start = end;
        }
        let missed = (missing.len() - missed) as u64;
        self.misses.fetch_add(missed, Ordering::Relaxed);
        self.hits
            .fetch_add(keys.len() as u64 - missed, Ordering::Relaxed);
    }

    /// The value of `key` in the locked shard `g` (marking it used),
    /// counted as a hit or a miss.
    fn lookup<Q>(&self, mut g: MutexGuard<'_, Shard<K, V, S>>, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let hit = match g.map.get(key) {
            Some(&pos) => {
                let slot = g.ring[pos].as_mut().expect("mapped slot is live");
                slot.referenced = true;
                Some(slot.value.clone())
            }
            None => None,
        };
        drop(g);
        let counter = if hit.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        hit
    }

    /// Cache `key → value`, charged `cost` bytes, evicting by CLOCK to stay
    /// within the budget. A value already cached is kept as is.
    pub fn insert(&self, key: K, value: V, cost: usize) {
        if cost > self.shard_budget || cost > u32::MAX as usize {
            return;
        }
        let g = self.shard(&key);
        self.insert_locked(g, key, value, cost);
    }

    /// [`insert`](Self::insert) a value read at `generation` (adopted first
    /// if newer): dropped when the cache has moved past it, checked under
    /// the shard's lock — so a value read before a change of meaning is
    /// never cached after it (see the module docs).
    pub fn insert_at(&self, key: K, value: V, cost: usize, generation: u64) {
        if cost > self.shard_budget || cost > u32::MAX as usize {
            return;
        }
        self.advance(generation);
        let g = self.shard(&key);
        if g.generation != generation {
            return;
        }
        self.insert_locked(g, key, value, cost);
    }

    fn insert_locked(&self, mut g: MutexGuard<'_, Shard<K, V, S>>, key: K, value: V, cost: usize) {
        if g.map.contains_key(&key) {
            return;
        }
        let (mut evicted, mut freed) = (0u64, 0usize);
        while g.bytes + cost > self.shard_budget {
            match g.evict_one() {
                Some(c) => {
                    evicted += 1;
                    freed += c;
                }
                None => break,
            }
        }
        let slot = Slot {
            key: key.clone(),
            value,
            cost: cost as u32,
            // A new entry gets no second chance until it is used again, so a
            // one-pass scan cannot flush the entries that are re-used.
            referenced: false,
        };
        let pos = match g.holes.pop() {
            Some(pos) => {
                g.ring[pos] = Some(slot);
                pos
            }
            None => {
                g.ring.push(Some(slot));
                g.ring.len() - 1
            }
        };
        g.map.insert(key, pos);
        g.bytes += cost;
        // The totals change under the shard's lock, so a concurrent clear of
        // this shard never subtracts more than was added.
        self.entries.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(cost, Ordering::Relaxed);
        if evicted > 0 {
            self.entries.fetch_sub(evicted as usize, Ordering::Relaxed);
            self.bytes.fetch_sub(freed, Ordering::Relaxed);
        }
        drop(g);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Entries resident.
    pub fn len(&self) -> usize {
        self.entries.load(Ordering::Relaxed)
    }

    /// Whether nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes charged to the resident entries.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// `(hits, misses, evictions, invalidations)`.
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.evictions.load(Ordering::Relaxed),
            self.invalidations.load(Ordering::Relaxed),
        )
    }
}

/// `(space, id) → Arc<str>`: the out-of-core dictionary's id → string cache.
/// Its keys are ids, so it hashes with the engine's fast FxHash.
pub struct TermCache {
    inner: ClockCache<u64, Arc<str>, FxBuildHasher>,
}

fn term_key(space: Space, id: u32) -> u64 {
    (space as u64) << 32 | u64::from(id)
}

impl TermCache {
    /// A cache of at most `budget` charged bytes.
    pub fn new(budget: usize) -> TermCache {
        TermCache {
            inner: ClockCache::new(budget),
        }
    }

    /// See [`ClockCache::check_generation`].
    pub fn check_generation(&self, generation: u64) {
        self.inner.check_generation(generation)
    }

    /// The cached string of `id` in `space`.
    pub fn get(&self, space: Space, id: u32) -> Option<Arc<str>> {
        self.inner.get(&term_key(space, id))
    }

    /// Whether the string of `id` in `space` is cached (no counters move).
    pub fn contains(&self, space: Space, id: u32) -> bool {
        self.inner.contains(&term_key(space, id))
    }

    /// Cache the string of `id` in `space`.
    pub fn insert(&self, space: Space, id: u32, s: Arc<str>) {
        let cost = s.len() + ENTRY_OVERHEAD;
        self.inner.insert(term_key(space, id), s, cost)
    }

    /// See [`ClockCache::get_at`].
    pub fn get_at(&self, space: Space, id: u32, generation: u64) -> Option<Arc<str>> {
        self.inner.get_at(&term_key(space, id), generation)
    }

    /// The cached strings of `ids` in `space` (see
    /// [`ClockCache::get_many_at`]).
    pub fn get_many_at(
        &self,
        space: Space,
        ids: impl Iterator<Item = u32>,
        generation: u64,
        missing: &mut Vec<usize>,
        f: &mut dyn FnMut(usize, Arc<str>),
    ) {
        let first = |s: &Arc<str>| s.as_bytes().first().copied().unwrap_or(0);
        let keys: Vec<u64> = ids.map(|id| term_key(space, id)).collect();
        self.inner.get_many_at(&keys, generation, first, missing, f);
    }

    /// See [`ClockCache::contains_at`].
    pub fn contains_at(&self, space: Space, id: u32, generation: u64) -> bool {
        self.inner.contains_at(&term_key(space, id), generation)
    }

    /// Cache the string of `id` in `space`, read at `generation` (see
    /// [`ClockCache::insert_at`]).
    pub fn insert_at(&self, space: Space, id: u32, s: Arc<str>, generation: u64) {
        let cost = s.len() + ENTRY_OVERHEAD;
        self.inner
            .insert_at(term_key(space, id), s, cost, generation)
    }

    /// The underlying cache.
    pub(crate) fn cache(&self) -> &ClockCache<u64, Arc<str>, FxBuildHasher> {
        &self.inner
    }

    /// Entries resident.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Bytes charged.
    pub fn bytes(&self) -> usize {
        self.inner.bytes()
    }

    /// The byte budget.
    pub fn budget(&self) -> usize {
        self.inner.budget()
    }

    /// `(hits, misses, evictions, invalidations)`.
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        self.inner.counters()
    }
}

/// `(space, key) → id`: the out-of-core dictionary's key → id cache (one
/// cache per space, each with a third of the budget).
pub struct KeyCache {
    spaces: [ClockCache<Arc<str>, u32>; 3],
}

impl KeyCache {
    /// A cache of at most `budget` charged bytes.
    pub fn new(budget: usize) -> KeyCache {
        KeyCache {
            spaces: [
                ClockCache::new(budget / 3),
                ClockCache::new(budget / 3),
                ClockCache::new(budget / 3),
            ],
        }
    }

    fn of(&self, space: Space) -> &ClockCache<Arc<str>, u32> {
        &self.spaces[space as usize]
    }

    /// See [`ClockCache::check_generation`].
    pub fn check_generation(&self, generation: u64) {
        for c in &self.spaces {
            c.check_generation(generation);
        }
    }

    /// The cached id of `key` in `space`.
    pub fn get(&self, space: Space, key: &str) -> Option<u32> {
        self.of(space).get(key)
    }

    /// Cache `key → id` in `space`.
    pub fn insert(&self, space: Space, key: &str, id: u32) {
        let cost = key.len() + ENTRY_OVERHEAD;
        self.of(space).insert(Arc::from(key), id, cost)
    }

    /// See [`ClockCache::get_at`].
    pub fn get_at(&self, space: Space, key: &str, generation: u64) -> Option<u32> {
        self.of(space).get_at(key, generation)
    }

    /// Cache `key → id` in `space`, read at `generation` (see
    /// [`ClockCache::insert_at`]).
    pub fn insert_at(&self, space: Space, key: &str, id: u32, generation: u64) {
        let cost = key.len() + ENTRY_OVERHEAD;
        self.of(space)
            .insert_at(Arc::from(key), id, cost, generation)
    }

    /// Entries resident.
    pub fn len(&self) -> usize {
        self.spaces.iter().map(ClockCache::len).sum()
    }

    /// Whether nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes charged.
    pub fn bytes(&self) -> usize {
        self.spaces.iter().map(ClockCache::bytes).sum()
    }

    /// The byte budget.
    pub fn budget(&self) -> usize {
        self.spaces.iter().map(ClockCache::budget).sum()
    }

    /// `(hits, misses, evictions, invalidations)` summed over the spaces
    /// (an invalidation counts once).
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        let mut out = (0, 0, 0, 0);
        for c in &self.spaces {
            let (h, m, e, i) = c.counters();
            out.0 += h;
            out.1 += m;
            out.2 += e;
            out.3 = out.3.max(i);
        }
        out
    }
}

/// `(space, key)` known **not** to be interned: an out-of-core
/// dictionary's negative cache, which spares a query that turns the same
/// computed value into an id again and again (a `BIND` result, a function's
/// answer — usually not a stored term) a B+tree descent per row. One cache
/// per space; the literal space, where computed values land, gets three
/// quarters of the budget, the entity and predicate spaces an eighth each.
///
/// The generation of every lookup and insert is the write generation of the
/// pages the key was looked up in (the kvstore pager's
/// [`write_generation`](crate::kvstore::pager::Pager::write_generation)),
/// which moves with every page write and every rolled-back operation: an
/// entry only answers a reader that sees the same pages, so no term written
/// since — by whatever path — is ever reported absent.
///
/// Admission: while a space's cache has room, every absence is cached. Once
/// it is full (within one shard's share of its budget), an absence is
/// cached only on its key's second miss (since
/// the space's [`Doorkeeper`] was last cleared): a query whose computed keys
/// are all different — each looked up once — would otherwise pay an insert
/// and an eviction per row for entries nobody asks for again, and push out
/// the ones that are (review: such a query was about 10 % slower than with
/// no cache at all). The doorkeeper only decides what is cached, never what
/// a look-up answers.
pub(crate) struct AbsentKeyCache {
    spaces: [ClockCache<Arc<str>, ()>; 3],
    doorkeepers: [Doorkeeper; 3],
}

/// Bits of a [`Doorkeeper`]: 8 KiB per space.
const DOORKEEPER_BITS: usize = 1 << 16;

/// A first-sighting filter (TinyLFU's "doorkeeper"): a bit per hash of the
/// keys missed since it was last cleared. A key whose bit is set was (most
/// likely) missed before; a collision only admits a key one miss early. It
/// is cleared when half its bits are set, so it remembers about the last
/// `DOORKEEPER_BITS / 2` first misses.
struct Doorkeeper {
    bits: Box<[AtomicU64]>,
    /// Bits set since the last clear (approximate under races, which only
    /// move the next clear).
    set: AtomicUsize,
    hasher: RandomState,
}

impl Doorkeeper {
    fn new() -> Doorkeeper {
        Doorkeeper {
            bits: (0..DOORKEEPER_BITS / 64)
                .map(|_| AtomicU64::new(0))
                .collect(),
            set: AtomicUsize::new(0),
            hasher: RandomState::new(),
        }
    }

    /// Whether `key` was missed before since the last clear; records this
    /// miss.
    fn seen_before(&self, key: &str) -> bool {
        let bit = (self.hasher.hash_one(key) as usize) % DOORKEEPER_BITS;
        let (word, mask) = (&self.bits[bit / 64], 1u64 << (bit % 64));
        if word.fetch_or(mask, Ordering::Relaxed) & mask != 0 {
            return true;
        }
        if self.set.fetch_add(1, Ordering::Relaxed) + 1 >= DOORKEEPER_BITS / 2 {
            self.set.store(0, Ordering::Relaxed);
            for w in self.bits.iter() {
                w.store(0, Ordering::Relaxed);
            }
        }
        false
    }
}

impl AbsentKeyCache {
    /// A cache of at most `budget` charged bytes.
    pub fn new(budget: usize) -> AbsentKeyCache {
        let eighth = budget / 8;
        let mut spaces = [
            ClockCache::new(eighth),
            ClockCache::new(eighth),
            ClockCache::new(eighth),
        ];
        spaces[Space::Literal as usize] = ClockCache::new(budget - 2 * eighth);
        AbsentKeyCache {
            spaces,
            doorkeepers: [Doorkeeper::new(), Doorkeeper::new(), Doorkeeper::new()],
        }
    }

    fn of(&self, space: Space) -> &ClockCache<Arc<str>, ()> {
        &self.spaces[space as usize]
    }

    /// Whether `key` is known to be absent from `space` in the pages at
    /// write generation `generation` (counted as a hit or a miss; see
    /// [`ClockCache::get_at`]).
    pub fn contains_at(&self, space: Space, key: &str, generation: u64) -> bool {
        self.of(space).get_at(key, generation).is_some()
    }

    /// Record that `key` is absent from `space` in the pages at write
    /// generation `generation` (see [`ClockCache::insert_at`]) — once the
    /// space's cache is full, only on the key's second miss (see the type's
    /// docs).
    pub fn insert_at(&self, space: Space, key: &str, generation: u64) {
        let cache = self.of(space);
        // Full: within one shard's share of the budget (each shard evicts on
        // its own, so the total stays a little below the budget).
        let full = cache.bytes() >= cache.budget() - cache.budget() / SHARDS;
        if full && !self.doorkeepers[space as usize].seen_before(key) {
            return;
        }
        let cost = key.len() + ENTRY_OVERHEAD;
        cache.insert_at(Arc::from(key), (), cost, generation)
    }

    /// Entries resident.
    pub fn len(&self) -> usize {
        self.spaces.iter().map(ClockCache::len).sum()
    }

    /// Bytes charged.
    pub fn bytes(&self) -> usize {
        self.spaces.iter().map(ClockCache::bytes).sum()
    }

    /// The byte budget.
    pub fn budget(&self) -> usize {
        self.spaces.iter().map(ClockCache::budget).sum()
    }

    /// `(hits, misses, evictions, invalidations)` summed over the spaces
    /// (an invalidation counts once).
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        let mut out = (0, 0, 0, 0);
        for c in &self.spaces {
            let (h, m, e, i) = c.counters();
            out.0 += h;
            out.1 += m;
            out.2 += e;
            out.3 = out.3.max(i);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review: an absent-key cache admits every absence while it has room;
    /// once full, a key missed once is (but for a doorkeeper collision) not
    /// cached — no insert, no eviction — and one missed again is.
    #[test]
    fn a_full_absent_key_cache_admits_a_key_on_its_second_miss() {
        let c = AbsentKeyCache::new(64 << 10);
        let key = |i: u32| format!("\"computed value {i:010}\"");
        // While there is room: cached on the first miss.
        c.insert_at(Space::Literal, &key(0), 0);
        assert!(c.contains_at(Space::Literal, &key(0), 0));
        let lit = c.of(Space::Literal);
        let mut i = 1;
        while lit.bytes() < lit.budget() - lit.budget() / SHARDS {
            c.insert_at(Space::Literal, &key(i), 0);
            i += 1;
        }
        // Full: one miss each of 1000 new keys evicts (almost) nothing.
        let evictions = lit.counters().2;
        for j in 0..1000 {
            c.insert_at(Space::Literal, &key(1_000_000 + j), 0);
        }
        let admitted = lit.counters().2 - evictions;
        assert!(admitted < 200, "{admitted} keys missed once were cached");
        // A second miss caches each.
        for j in 0..50 {
            c.insert_at(Space::Literal, &key(2_000_000 + j), 0);
            c.insert_at(Space::Literal, &key(2_000_000 + j), 0);
        }
        for j in 0..50 {
            assert!(c.contains_at(Space::Literal, &key(2_000_000 + j), 0), "{j}");
        }
        assert!(lit.bytes() <= lit.budget());
    }

    /// Many keys at once are what as many look-ups give: the values, the marks for
    /// the eviction, the counters, whatever the order and the number of the keys.
    #[test]
    fn many_keys_at_once_are_as_many_look_ups() {
        let c: ClockCache<u64, Arc<str>> = ClockCache::new(1 << 20);
        for i in (0..3000u64).step_by(3) {
            c.insert_at(i, Arc::from(format!("value {i}")), 100, 1);
        }
        let first = |s: &Arc<str>| s.as_bytes()[0];
        // Scattered, some twice, some missing.
        let keys: Vec<u64> = (0..2500u64).map(|i| i * 7919 % 2048).collect();
        for n in [0, 1, 31, 32, 33, 700, 2500] {
            let (hits, misses, ..) = c.counters();
            let (mut missing, mut found) = (vec![usize::MAX], vec![None; n]);
            c.get_many_at(&keys[..n], 1, first, &mut missing, &mut |i, value| {
                assert_eq!(found[i].replace(value), None, "{i} twice");
            });
            assert_eq!(missing.remove(0), usize::MAX, "what was there stays");
            missing.sort_unstable();
            let absent = |i: &usize| found[*i].is_none();
            assert_eq!(missing, (0..n).filter(absent).collect::<Vec<_>>());
            for (key, value) in keys.iter().zip(&found) {
                let want = key.is_multiple_of(3).then(|| format!("value {key}"));
                assert_eq!(value.as_deref(), want.as_deref(), "{key}");
            }
            let missed = missing.len() as u64;
            assert_eq!(c.counters().0, hits + n as u64 - missed);
            assert_eq!(c.counters().1, misses + missed);
        }
        // A reader of an earlier generation is given nothing, a later one empties
        // the cache.
        for (generation, left) in [(0, 1000), (2, 0)] {
            let mut missing = Vec::new();
            let none = &mut |_, _| panic!("a value of another generation");
            c.get_many_at(&[0, 3, 6], generation, first, &mut missing, none);
            missing.sort_unstable();
            assert_eq!((missing, c.len()), (vec![0, 1, 2], left));
        }
        // What was read so is in use: the next entries take the others' room. (All
        // keys are of one shard, which has room for ten: which shard a key is of
        // differs from cache to cache.)
        let c: ClockCache<u64, Arc<str>> = ClockCache::new(SHARDS * 1000);
        let shard = |i: &u64| (c.hasher.hash_one(i) >> 40) as usize % SHARDS;
        let keys: Vec<u64> = (0..).filter(|i| shard(i) == 0).take(15).collect();
        let (old, new) = keys.split_at(10);
        for &i in old {
            c.insert(i, Arc::from("old"), 100);
        }
        // Without the marks these three would be the first to go.
        c.get_many_at(&old[..3], 0, first, &mut Vec::new(), &mut |_, _| {});
        for &i in new {
            c.insert(i, Arc::from("new"), 100);
        }
        assert_eq!(c.counters().2, 5, "one goes for each that comes");
        let left: Vec<u64> = keys.iter().filter(|i| c.contains(i)).copied().collect();
        assert_eq!(left, [&old[..3], &old[8..], new].concat());
    }

    #[test]
    fn stays_within_its_budget_and_keeps_hot_entries() {
        let budget = 1 << 16;
        let c: ClockCache<u64, Arc<str>> = ClockCache::new(budget);
        let hot: Arc<str> = Arc::from("hot".repeat(10));
        c.insert(0, Arc::clone(&hot), 30 + ENTRY_OVERHEAD);
        for i in 1..10_000u64 {
            // Touch the hot entry every round: CLOCK keeps it.
            assert_eq!(c.get(&0).as_deref(), Some(&*hot), "round {i}");
            c.insert(i, Arc::from(format!("value {i}")), 100);
            assert!(c.bytes() <= budget, "{} > {budget}", c.bytes());
        }
        let (_, _, evictions, _) = c.counters();
        assert!(evictions > 0);
        assert!(!c.is_empty() && c.len() < 10_000);
    }

    #[test]
    fn oversized_entries_are_not_cached() {
        let c: ClockCache<u64, u32> = ClockCache::new(SHARDS * 100);
        c.insert(1, 1, 101);
        assert_eq!(c.get(&1), None);
        c.insert(2, 2, 100);
        assert_eq!(c.get(&2), Some(2));
    }

    #[test]
    fn a_new_generation_empties_the_cache() {
        let t = TermCache::new(1 << 20);
        t.check_generation(1);
        t.insert(Space::Entity, 5, Arc::from("<e>"));
        t.insert(Space::Predicate, 5, Arc::from("<p>"));
        assert_eq!(t.get(Space::Entity, 5).as_deref(), Some("<e>"));
        assert_eq!(t.get(Space::Predicate, 5).as_deref(), Some("<p>"));
        t.check_generation(1);
        assert_eq!(t.cache().len(), 2);
        t.check_generation(2);
        assert_eq!(t.get(Space::Entity, 5), None);
        assert_eq!(t.cache().len(), 0);
        assert_eq!(t.cache().bytes(), 0);
        let k = KeyCache::new(1 << 20);
        k.insert(Space::Literal, "\"x\"", 7);
        assert_eq!(k.get(Space::Literal, "\"x\""), Some(7));
        assert_eq!(k.get(Space::Entity, "\"x\""), None, "spaces are separate");
        k.check_generation(9);
        assert!(k.is_empty());
    }

    /// Review disk#6 / db#20: a value read at an older generation is not
    /// cached once the cache moved on — whichever of the two happens first
    /// — and a reader of an older generation gets no answer from a newer one.
    #[test]
    fn a_value_read_at_an_older_generation_is_not_cached() {
        let c: ClockCache<u64, u32> = ClockCache::new(1 << 16);
        c.insert_at(1, 10, 8, 3);
        assert_eq!(c.get_at(&1, 3), Some(10));
        // The cache moves to generation 4 (a free), then the late insert of
        // a value read at 3 arrives: dropped.
        c.advance(4);
        assert!(c.is_empty());
        c.insert_at(2, 20, 8, 3);
        assert_eq!(c.get_at(&2, 4), None, "a stale value was cached");
        assert!(!c.contains_at(&2, 4));
        // A reader still at 3 gets no answer from generation 4's entries.
        c.insert_at(5, 50, 8, 4);
        assert_eq!(c.get_at(&5, 3), None);
        assert_eq!(c.get_at(&5, 4), Some(50));
        // An insert carrying a newer generation moves the cache there.
        c.insert_at(6, 60, 8, 7);
        assert_eq!(c.generation(), 7);
        assert_eq!(c.get_at(&5, 7), None, "emptied by the move");
        assert_eq!(c.get_at(&6, 7), Some(60));
        assert_eq!(c.len(), 1);
        assert_eq!(c.bytes(), 8);
        assert_eq!(c.counters().3, 3, "generation changes: 0 to 3, to 4, to 7");
    }

    #[test]
    fn concurrent_use_is_consistent() {
        let c = Arc::new(TermCache::new(1 << 14));
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let c = Arc::clone(&c);
                std::thread::spawn(move || {
                    for i in 0..5_000u32 {
                        let id = (i * 7 + t) % 997;
                        match c.get(Space::Entity, id) {
                            Some(s) => assert_eq!(&*s, format!("<e{id}>")),
                            None => c.insert(Space::Entity, id, Arc::from(format!("<e{id}>"))),
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(c.cache().bytes() <= 1 << 14);
    }
}
