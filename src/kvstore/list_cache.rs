//! The long posting lists of a [`DiskTriples`](super::DiskTriples), kept in
//! memory while the store does not change, and the
//! [accounts](crate::store::list_account) that decide when a reader who
//! could do without a predicate's pair list reads it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::model::id::{EntityLiteralId, PredId};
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

/// Bytes charged per cached list on top of its entries.
pub(super) const LIST_ENTRY_OVERHEAD: usize = 64;

/// Which long posting list a [`ListCache`] entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ListKey {
    SByPo(PredId, EntityLiteralId),
    PsByO(EntityLiteralId),
    SoByP(PredId),
    SubsByP(PredId),
    ObjsByP(PredId),
}

/// A cached posting list.
#[derive(Clone)]
pub(super) enum CachedList {
    Ids(Arc<[u32]>),
    Pairs(Arc<[(u32, u32)]>),
}

impl CachedList {
    fn bytes(&self) -> usize {
        LIST_ENTRY_OVERHEAD
            + match self {
                CachedList::Ids(v) => v.len() * 4,
                CachedList::Pairs(v) => v.len() * 8,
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

/// The long posting lists of the committed store (a class's members, a
/// predicate's pairs), decoded once from their B+ tree leaves and kept until
/// the store changes: the epoch they were read at is checked on every
/// lookup, and a write moves it. Bounded by [`LIST_CACHE_BYTES`] (the oldest
/// entries go first); lists shorter than [`LIST_CACHE_MIN_LEN`] are never
/// cached (a point read of them is cheap). An answer from the cache is the
/// very list the decode gave, so results and their order do not change.
#[derive(Default)]
pub(super) struct ListCache {
    epoch: u64,
    bytes: usize,
    order: VecDeque<ListKey>,
    lists: HashMap<ListKey, CachedList>,
    accounts: ListAccounts,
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
        self.lists.get(&key).cloned()
    }

    pub(super) fn put(&mut self, epoch: u64, key: ListKey, list: CachedList) {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        let cost = list.bytes();
        if cost > LIST_CACHE_BYTES || self.lists.contains_key(&key) {
            return;
        }
        while self.bytes + cost > LIST_CACHE_BYTES {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(gone) = self.lists.remove(&old) {
                self.bytes -= gone.bytes();
            }
        }
        if let (ListKey::SoByP(pred), CachedList::Pairs(pairs)) = (key, &list) {
            let first = pairs.first().map_or(0, |x| x.0);
            self.accounts.read(epoch, pred, first, true);
        }
        self.bytes += cost;
        self.order.push_back(key);
        self.lists.insert(key, list);
    }

    /// What the pair list of `pred`, `pairs` long, costs a reader at `epoch`
    /// that could do without it
    /// ([`TripleSource::pair_list_cost`](crate::store::TripleSource::pair_list_cost)):
    /// nothing when it is here, else its [price](ListAccounts::price).
    pub(super) fn price(&mut self, epoch: u64, pred: PredId, pairs: u64) -> u64 {
        if self.get(epoch, ListKey::SoByP(pred)).is_some() {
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
        self.order.clear();
        self.lists.clear();
    }
}
