//! The long posting lists of a [`DiskTriples`](super::DiskTriples), kept in
//! memory while the store does not change, and the
//! [accounts](crate::store::list_account) that decide when a reader who
//! could do without a predicate's pair list reads it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::model::id::{EntityLiteralId, PredId};
use crate::signature::Signature;
use crate::store::list_account::{ListAccounts, PairList};

use super::store::{PAIR_READ_COST, TRIPLE_PASS};

/// Lists with at least this many entries are kept in the [`ListCache`].
pub(super) const LIST_CACHE_MIN_LEN: usize = 2048;
// A full scan's pass holds a cacheable list only as its first predicate,
// where `for_each_committed_triple` looks the list up.
const _: () = assert!(LIST_CACHE_MIN_LEN >= TRIPLE_PASS);

/// The byte budget of the [`ListCache`] (entries are charged 4 or 8 bytes
/// each, plus [`LIST_ENTRY_OVERHEAD`]).
pub(super) const LIST_CACHE_BYTES: usize = 32 << 20;

/// Bytes charged per cached list on top of its entries: its key, twice, and
/// its place in the map.
pub(super) const LIST_ENTRY_OVERHEAD: usize = 512;

/// Which long posting list a [`ListCache`] entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ListKey {
    SByPo(PredId, EntityLiteralId),
    PsByO(EntityLiteralId),
    SoByP(PredId),
    SubsByP(PredId),
    ObjsByP(PredId),
    /// The entities with these predicate bits
    /// ([`TripleSource::listed_entities`](crate::store::TripleSource::listed_entities)).
    Entities(Signature),
}

/// A cached posting list.
#[derive(Clone)]
pub(super) enum CachedList {
    Ids(Arc<[u32]>),
    Pairs(Arc<[(u32, u32)]>),
    /// A set made of posting lists.
    Set(Arc<Vec<u32>>),
}

impl CachedList {
    fn bytes(&self) -> usize {
        LIST_ENTRY_OVERHEAD
            + match self {
                CachedList::Ids(v) => v.len() * 4,
                CachedList::Pairs(v) => v.len() * 8,
                CachedList::Set(v) => v.capacity() * 4,
            }
    }
}

/// A posting list lent by the [`ListCache`] or just read from the store.
pub(super) enum Listed<T> {
    Cached(Arc<[T]>),
    Read(Vec<T>),
}

impl<T: Copy> Listed<T> {
    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Listed::Cached(list) => list,
            Listed::Read(list) => list,
        }
    }

    pub(super) fn into_vec(self) -> Vec<T> {
        match self {
            Listed::Cached(list) => list.to_vec(),
            Listed::Read(list) => list,
        }
    }
}

/// A cached list and its place in [`ListCache::order`].
struct Entry {
    list: CachedList,
    /// What it saves whoever asks for it, per byte ([`worth`]).
    worth: u64,
    place: (u64, u64),
}

/// The long posting lists of the committed store (a class's members, a
/// predicate's pairs) and the sets of entities made of them, decoded once
/// from their B+ tree leaves and kept until the store changes: the epoch they
/// were read at is checked on every lookup, and a write moves it. Lists
/// shorter than [`LIST_CACHE_MIN_LEN`] are never cached (a point read of them
/// is cheap). An answer from the cache is the very list the decode gave, so
/// results and their order do not change.
///
/// Bounded by [`LIST_CACHE_BYTES`]. To make room it drops what saves the
/// least work for the bytes it takes, and among equals what was asked for
/// least recently; but whatever has not been asked for while others were
/// dropped loses rank to what is new or in use, however much it would save
/// ("greedy dual size").
/// So a set of a few entities that took whole predicates to find is not
/// given up for a pair list of megabytes that is read again in no time, and
/// queries that want more lists than there is room for do not take turns in
/// pushing out everything.
#[derive(Default)]
pub(super) struct ListCache {
    epoch: u64,
    bytes: usize,
    /// The keys by rank — the worth of the entry above that of what had been
    /// dropped when it was last asked for — and then by when that was. The
    /// first is the next to go.
    order: BTreeMap<(u64, u64), ListKey>,
    /// The rank of what was dropped last.
    floor: u64,
    /// Counts the times an entry got its place.
    placed: u64,
    lists: HashMap<ListKey, Entry>,
    accounts: ListAccounts,
}

/// What an entry of `bytes` bytes that took `cost` to make (see
/// [`list_account`](crate::store::list_account)) is worth per KiB: something,
/// or what is out of use would never lose rank.
fn worth(cost: u64, bytes: usize) -> u64 {
    (cost.saturating_mul(1024) / (bytes as u64).max(1)).max(1)
}

/// The pair list of `pred`, `pairs` long, as [`ListCache`]'s store reads it.
pub(super) fn pair_list(pred: PredId, pairs: u64) -> PairList {
    let longest = (LIST_CACHE_BYTES - LIST_ENTRY_OVERHEAD) / 8;
    PairList {
        pred,
        pairs,
        per_pair: PAIR_READ_COST,
        kept: (LIST_CACHE_MIN_LEN as u64..=longest as u64).contains(&pairs),
    }
}

impl ListCache {
    /// The cached list of `key` at `epoch` (emptying a cache of an older one).
    pub(super) fn get(&mut self, epoch: u64, key: ListKey) -> Option<CachedList> {
        if self.epoch != epoch {
            self.clear(epoch);
            return None;
        }
        let entry = self.lists.get_mut(&key)?;
        // (The entry placed last has its place already.)
        if entry.place.1 != self.placed {
            self.order.remove(&entry.place);
            self.placed += 1;
            entry.place = (self.floor.saturating_add(entry.worth), self.placed);
            self.order.insert(entry.place, key);
        }
        Some(entry.list.clone())
    }

    /// Keep `list`, which took `cost` to make (in the unit of
    /// [`list_account`](crate::store::list_account)).
    pub(super) fn put(&mut self, epoch: u64, key: ListKey, list: CachedList, cost: u64) {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        let bytes = list.bytes();
        if bytes > LIST_CACHE_BYTES || self.lists.contains_key(&key) {
            return;
        }
        while self.bytes + bytes > LIST_CACHE_BYTES {
            let Some(((rank, _), old)) = self.order.pop_first() else {
                break;
            };
            self.floor = rank;
            if let Some(gone) = self.lists.remove(&old) {
                self.bytes -= gone.list.bytes();
            }
        }
        if let (ListKey::SoByP(pred), CachedList::Pairs(pairs)) = (key, &list) {
            let first = pairs.first().map_or(0, |x| x.0);
            self.accounts.read(epoch, pred, first, true);
        }
        let worth = worth(cost, bytes);
        self.placed += 1;
        let place = (self.floor.saturating_add(worth), self.placed);
        self.bytes += bytes;
        self.order.insert(place, key);
        self.lists.insert(key, Entry { list, worth, place });
    }

    /// What the pair list of `pred`, `pairs` long, costs a reader at `epoch`
    /// that could do without it
    /// ([`TripleSource::pair_list_cost`](crate::store::TripleSource::pair_list_cost)):
    /// nothing when it is here, else its [price](ListAccounts::price).
    pub(super) fn price(&mut self, epoch: u64, pred: PredId, pairs: u64) -> u64 {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        if self.lists.contains_key(&ListKey::SoByP(pred)) {
            return 0;
        }
        self.accounts.price(epoch, &pair_list(pred, pairs))
    }

    /// The accounts of the pair lists.
    pub(super) fn accounts(&mut self) -> &mut ListAccounts {
        &mut self.accounts
    }

    /// How many lists it holds.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lists.len()
    }

    pub(super) fn clear(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.bytes = 0;
        self.floor = 0;
        self.order.clear();
        self.lists.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::EdgeDir;

    /// A cache at epoch 0, a pair list three of which fill it, and its cost.
    fn third() -> (ListCache, CachedList, u64) {
        let n = LIST_CACHE_BYTES / 4 / 8;
        let list = CachedList::Pairs(vec![(1, 1); n].into());
        (ListCache::default(), list, n as u64 * PAIR_READ_COST)
    }

    /// Asks for `key`, and has it read again when it is not held.
    fn ask(cache: &mut ListCache, key: ListKey, list: &CachedList, cost: u64) -> bool {
        let held = cache.get(0, key).is_some();
        if !held {
            cache.put(0, key, list.clone(), cost);
        }
        let bytes: usize = cache.lists.values().map(|e| e.list.bytes()).sum();
        assert_eq!(cache.bytes, bytes);
        assert!(bytes <= LIST_CACHE_BYTES);
        assert_eq!(cache.order.len(), cache.lists.len());
        held
    }

    fn set_key(pred: PredId) -> ListKey {
        let mut bits = Signature::new();
        bits.encode_query_edge(Some(pred), None, EdgeDir::Out);
        ListKey::Entities(bits)
    }

    /// Queries that take turns over more pair lists than there is room for
    /// do not push out the small sets they also ask for, which took as much
    /// to make as the longest of those lists.
    #[test]
    fn long_lists_do_not_push_out_small_sets_in_use() {
        let (mut cache, list, cost) = third();
        let set = CachedList::Set(Arc::new(vec![1, 2, 3]));
        for round in 0..10 {
            for pred in 0..6 {
                ask(&mut cache, ListKey::SoByP(pred), &list, cost);
                let held = ask(&mut cache, set_key(pred), &set, cost);
                assert_eq!(held, round > 0, "round {round}, set {pred}");
            }
        }
    }

    /// Of lists worth the same, one that is not asked for goes first, not the
    /// one that was read first.
    #[test]
    fn a_list_in_use_outlives_one_that_is_not() {
        let (mut cache, list, cost) = third();
        let used = ListKey::SoByP(100);
        ask(&mut cache, used, &list, cost);
        for pred in 0..20 {
            ask(&mut cache, ListKey::SoByP(pred), &list, cost);
            assert!(ask(&mut cache, used, &list, cost), "after {pred}");
        }
    }

    /// Whatever a list would save, nobody asks for it any more: it makes room
    /// in the end.
    #[test]
    fn a_list_out_of_use_goes_in_the_end() {
        let (mut cache, list, cost) = third();
        let dear = ListKey::SoByP(100);
        ask(&mut cache, dear, &list, 50 * cost);
        let gone = (0..1000).find(|&pred| {
            ask(&mut cache, ListKey::SoByP(pred), &list, cost);
            !cache.lists.contains_key(&dear)
        });
        assert!(gone.is_some_and(|n| n > 50), "{gone:?}");
    }

    /// A store that changed holds nothing, and ranks begin anew.
    #[test]
    fn a_new_epoch_empties_the_cache() {
        let (mut cache, list, cost) = third();
        for pred in 0..9 {
            ask(&mut cache, ListKey::SoByP(pred), &list, cost);
        }
        assert!(cache.floor > 0 && cache.len() > 0);
        assert!(cache.get(1, ListKey::SoByP(8)).is_none());
        assert_eq!((cache.floor, cache.len(), cache.bytes), (0, 0, 0));
        assert!(cache.order.is_empty());
        cache.put(2, ListKey::SoByP(8), list, cost);
        assert!(cache.get(2, ListKey::SoByP(8)).is_some());
        assert_eq!(cache.price(2, 8, 5000), 0);
    }
}
