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

/// The byte budget of the posting lists in the [`ListCache`] (charged 4 or 8
/// bytes an entry, and [`LIST_ENTRY_OVERHEAD`] a list).
pub(super) const LIST_CACHE_BYTES: usize = 32 << 20;

/// The byte budget of the sets of entities, beside that of the lists: a query
/// whose lists just fit must not read one of them again each time for the
/// sake of the sets it also uses.
pub(super) const SET_CACHE_BYTES: usize = 16 << 20;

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

/// Lists that share a budget: what was asked for least recently makes room
/// for another.
struct Shelf {
    budget: usize,
    bytes: usize,
    /// Counts the times a list was asked for, or added.
    asked: u64,
    /// The keys by when that last was; the first is the next to go.
    order: BTreeMap<u64, ListKey>,
    /// The lists, with their places in `order`.
    lists: HashMap<ListKey, (CachedList, u64)>,
}

impl Shelf {
    fn new(budget: usize) -> Shelf {
        Shelf {
            budget,
            bytes: 0,
            asked: 0,
            order: BTreeMap::new(),
            lists: HashMap::new(),
        }
    }

    fn get(&mut self, key: ListKey) -> Option<CachedList> {
        let (list, place) = self.lists.get_mut(&key)?;
        // (The list asked for last has its place already.)
        if *place != self.asked {
            self.order.remove(place);
            self.asked += 1;
            *place = self.asked;
            self.order.insert(*place, key);
        }
        Some(list.clone())
    }

    /// `false`: it is here already, or longer than the budget.
    fn put(&mut self, key: ListKey, list: CachedList) -> bool {
        let bytes = list.bytes();
        if bytes > self.budget || self.lists.contains_key(&key) {
            return false;
        }
        while self.bytes + bytes > self.budget {
            let Some((_, old)) = self.order.pop_first() else {
                break;
            };
            if let Some((gone, _)) = self.lists.remove(&old) {
                self.bytes -= gone.bytes();
            }
        }
        self.asked += 1;
        self.bytes += bytes;
        self.order.insert(self.asked, key);
        self.lists.insert(key, (list, self.asked));
        true
    }

    fn clear(&mut self) {
        *self = Shelf::new(self.budget);
    }
}

/// The long posting lists of the committed store (a class's members, a
/// predicate's pairs) and the sets of entities made of them, decoded once
/// from their B+ tree leaves and kept until the store changes: the epoch they
/// were read at is checked on every lookup, and a write moves it. Lists
/// shorter than [`LIST_CACHE_MIN_LEN`] are never cached (a point read of them
/// is cheap). An answer from the cache is the very list the decode gave, so
/// results and their order do not change.
///
/// Bounded by [`LIST_CACHE_BYTES`] for the lists and [`SET_CACHE_BYTES`] for
/// the sets; what was asked for least recently goes first. (Not what is the
/// cheapest to read again: once a set is kept, the dear lists it was made of
/// are out of use, and would hold their places against the pair lists its
/// query goes on to read.)
pub(super) struct ListCache {
    epoch: u64,
    lists: Shelf,
    sets: Shelf,
    accounts: ListAccounts,
}

impl Default for ListCache {
    fn default() -> ListCache {
        ListCache {
            epoch: 0,
            lists: Shelf::new(LIST_CACHE_BYTES),
            sets: Shelf::new(SET_CACHE_BYTES),
            accounts: ListAccounts::default(),
        }
    }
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
    /// Where the list of `key` is kept.
    fn shelf(&mut self, key: &ListKey) -> &mut Shelf {
        match key {
            ListKey::Entities(_) => &mut self.sets,
            _ => &mut self.lists,
        }
    }

    /// The cached list of `key` at `epoch` (emptying a cache of an older one).
    pub(super) fn get(&mut self, epoch: u64, key: ListKey) -> Option<CachedList> {
        if self.epoch != epoch {
            self.clear(epoch);
            return None;
        }
        self.shelf(&key).get(key)
    }

    /// Keep `list`, if there is room for it.
    pub(super) fn put(&mut self, epoch: u64, key: ListKey, list: CachedList) {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        let first = match &list {
            CachedList::Pairs(pairs) => pairs.first().map_or(0, |x| x.0),
            _ => 0,
        };
        if let (true, ListKey::SoByP(pred)) = (self.shelf(&key).put(key, list), key) {
            self.accounts.read(epoch, pred, first, true);
        }
    }

    /// Whether the list of `key` is here, at the epoch last asked for.
    pub(super) fn holds(&self, key: &ListKey) -> bool {
        self.lists.lists.contains_key(key) || self.sets.lists.contains_key(key)
    }

    /// Whether to [`put`](Self::put) the pair list of `pred`, `pairs` long,
    /// which a reader took in place of lookups: where there is room for it, or
    /// others have to make some once, when it is
    /// [wanted again](ListAccounts::wanted_again). After that the ones that
    /// are here stay. (Lists that do not fit in together and are wanted in
    /// turns would push each other out each time, and none would ever be
    /// here.)
    pub(super) fn has_place(&mut self, epoch: u64, pred: PredId, pairs: usize) -> bool {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        self.lists.bytes + LIST_ENTRY_OVERHEAD + pairs * 8 <= self.lists.budget
            || self.accounts.wanted_again(epoch, pred)
    }

    /// What the pair list of `pred`, `pairs` long, costs a reader at `epoch`
    /// that could do without it
    /// ([`TripleSource::pair_list_cost`](crate::store::TripleSource::pair_list_cost)):
    /// nothing when it is here, else its [price](ListAccounts::price).
    pub(super) fn price(&mut self, epoch: u64, pred: PredId, pairs: u64) -> u64 {
        if self.epoch != epoch {
            self.clear(epoch);
        }
        if self.holds(&ListKey::SoByP(pred)) {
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
        self.lists.lists.len() + self.sets.lists.len()
    }

    pub(super) fn clear(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.lists.clear();
        self.sets.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::EdgeDir;

    /// A cache at epoch 0, and a pair list three of which fill it.
    fn third() -> (ListCache, CachedList) {
        let list = CachedList::Pairs(vec![(1, 1); LIST_CACHE_BYTES / 4 / 8].into());
        (ListCache::default(), list)
    }

    /// Asks for `key`, and has it read again when it is not held.
    fn ask(cache: &mut ListCache, key: ListKey, list: &CachedList) -> bool {
        let held = cache.get(0, key).is_some();
        if !held {
            cache.put(0, key, list.clone());
        }
        for shelf in [&cache.lists, &cache.sets] {
            let bytes: usize = shelf.lists.values().map(|(list, _)| list.bytes()).sum();
            assert_eq!(shelf.bytes, bytes);
            assert!(bytes <= shelf.budget);
            assert_eq!(shelf.order.len(), shelf.lists.len());
        }
        held
    }

    fn set_key(pred: PredId) -> ListKey {
        let mut bits = Signature::new();
        bits.encode_query_edge(Some(pred), None, EdgeDir::Out);
        ListKey::Entities(bits)
    }

    /// The sets of a query do not cost its lists their place, nor the other
    /// way round; and the sets have a bound, too.
    #[test]
    fn lists_and_sets_have_room_of_their_own() {
        let (mut cache, list) = third();
        let half = CachedList::Set(Arc::new(vec![1; SET_CACHE_BYTES / 2 / 4 - 200]));
        for round in 0..3 {
            for i in 0..3 {
                assert_eq!(ask(&mut cache, ListKey::SoByP(i), &list), round > 0);
                let held = ask(&mut cache, set_key(i % 2), &half);
                assert_eq!(held, round > 0 || i == 2);
            }
        }
        assert!(!ask(&mut cache, set_key(2), &half));
        assert_eq!((cache.lists.lists.len(), cache.sets.lists.len()), (3, 2));
        let more = CachedList::Set(Arc::new(vec![1; SET_CACHE_BYTES / 4]));
        for _ in 0..2 {
            assert!(!ask(&mut cache, set_key(3), &more));
        }
        assert_eq!(cache.sets.lists.len(), 2);
    }

    /// The list that is not asked for goes first, not the one that was read
    /// first.
    #[test]
    fn a_list_in_use_outlives_one_that_is_not() {
        let (mut cache, list) = third();
        let used = ListKey::SoByP(100);
        ask(&mut cache, used, &list);
        for pred in 0..20 {
            ask(&mut cache, ListKey::SoByP(pred), &list);
            assert!(ask(&mut cache, used, &list), "after {pred}");
        }
    }

    /// A query makes a set of the subjects of two predicates, which it does
    /// not ask for again, and then reads their pair lists, which just fit:
    /// from the second time on it reads nothing.
    #[test]
    fn what_a_set_was_made_of_makes_room() {
        let mut cache = ListCache::default();
        let set = CachedList::Set(Arc::new(vec![1; 1 << 19]));
        let subjects = CachedList::Ids(vec![1; 1 << 20].into());
        let pairs = |len: usize| CachedList::Pairs(vec![(1, 1); len].into());
        let (short, long) = (pairs(7 << 17), pairs(3 << 20));
        for round in 0..3 {
            if !ask(&mut cache, set_key(1), &set) {
                assert_eq!(round, 0);
                for p in [1, 2] {
                    ask(&mut cache, ListKey::SubsByP(p), &subjects);
                }
            }
            for (p, list) in [(1, &short), (2, &long)] {
                let held = ask(&mut cache, ListKey::SoByP(p), list);
                assert_eq!(held, round > 0, "round {round}, list {p}");
            }
        }
    }

    /// A store that changed holds nothing.
    #[test]
    fn a_new_epoch_empties_the_cache() {
        let (mut cache, list) = third();
        for pred in 0..9 {
            ask(&mut cache, ListKey::SoByP(pred), &list);
        }
        ask(&mut cache, set_key(1), &CachedList::Set(Arc::default()));
        assert_eq!(cache.len(), 4);
        assert!(cache.get(1, ListKey::SoByP(8)).is_none());
        assert_eq!(
            (cache.len(), cache.lists.bytes, cache.sets.bytes),
            (0, 0, 0)
        );
        assert!(cache.lists.order.is_empty() && cache.sets.order.is_empty());
        cache.put(2, ListKey::SoByP(8), list);
        assert!(cache.get(2, ListKey::SoByP(8)).is_some());
        assert_eq!(cache.price(2, 8, 5000), 0);
    }
}
