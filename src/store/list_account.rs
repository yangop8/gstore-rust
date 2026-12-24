//! What a predicate's pair list costs the readers that could do without it,
//! and when one of them reads it — for the stores that have to read and sort
//! a whole predicate before its first pair (the on-disk ones).
//!
//! Two kinds of reader can do without the list:
//!
//! * A count of a subject star looks single subjects up instead
//!   ([`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost)).
//!   It is told the [`price`](ListAccounts::price), and reads the list where
//!   its lookups would cost more.
//! * A scan whose reader may stop early
//!   ([`TripleSource::for_each_so_by_p_early`](super::TripleSource::for_each_so_by_p_early))
//!   *walks* the predicate's subjects one by one. It is told how far it may
//!   [`walk`](ListAccounts::walk) before the list would have been cheaper,
//!   and says what the walk cost — whether its reader [`ended`](ListAccounts::ended)
//!   it, or it was [`cut`](ListAccounts::cut) and the list was read after all.
//!
//! Both go by one price, and by one account per predicate, so that no series
//! of queries, and no `EXISTS` that is evaluated for every outer row, pays
//! much more than twice what reading the list each time would cost:
//!
//! * A list that a cache *keeps* costs its readers once, and any walk is a
//!   price they would not have paid again. So what the walks cost is added
//!   up, whoever made them, and when it comes to the price of the list, the
//!   list is read: twice its price, once. A change of the store takes the
//!   list from the cache, and starts the sum again.
//! * A list that is *not kept* costs every reader its price. A walk its
//!   reader ended cost less than that; only a walk that was cut is a loss.
//!   The losses are added up, less what the ended walks saved: a walk may
//!   add up to one price to them, and none starts while they stand above
//!   half of it. Reading the list wears them off, an eighth of its price
//!   each time, so a predicate is walked again after a while. All walks in
//!   vain together cost at most one price, and an eighth of what the lists
//!   themselves do — also when the store changes between them: what a reader
//!   wants of a predicate seldom changes with it.
//!
//! Costs are in the unit of `pair_list_cost`: a lookup counts as 64.

use std::collections::HashMap;

use crate::model::id::{EntityLiteralId, PredId};

/// What a pair of a list costs when a query has asked for the list before and
/// the store's cache would keep it: a list wanted twice is probably wanted
/// again, and then costs nothing. Only until it has been kept once: a list
/// that was dropped since, for others in use, would be read again and again
/// at this price.
pub(crate) const PAIR_READ_AGAIN_COST: u64 = 8;

/// A list of fewer pairs is read at once: that takes less than a millisecond.
pub(crate) const WALKED_MIN: u64 = 2048;

/// The pair list of a predicate, as its store would read it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PairList {
    pub(crate) pred: PredId,
    /// How many pairs it has.
    pub(crate) pairs: u64,
    /// What reading and sorting one of them costs.
    pub(crate) per_pair: u64,
    /// Whether the store's cache would keep it.
    pub(crate) kept: bool,
}

impl PairList {
    /// What reading it costs.
    pub(crate) fn cost(&self) -> u64 {
        self.pairs.saturating_mul(self.per_pair)
    }
}

/// A walk over the subjects of a predicate: what it may cost, and what it has
/// found out when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Walk {
    /// What it may cost before the list is read (0: there is no walk). It may
    /// spend a little more: the last step is not cut short.
    pub(crate) budget: u64,
    /// What it has cost.
    pub(crate) spent: u64,
    /// No subject before this one has the predicate. A walk that has to pass
    /// all the subjects before it says so, for the next one.
    pub(crate) first: EntityLiteralId,
}

impl Walk {
    /// A walk of `budget` over all the subjects.
    pub(crate) fn within(budget: u64) -> Walk {
        Walk {
            budget,
            spent: 0,
            first: 0,
        }
    }

    /// What it may still spend.
    pub(crate) fn left(&self) -> u64 {
        self.budget.saturating_sub(self.spent)
    }
}

/// What the readers of one predicate have done since the store changed, but
/// for `lost`: since it was opened.
#[derive(Debug, Default, Clone, Copy)]
struct Account {
    /// A reader that could look its subjects up asked for the price.
    asked: bool,
    /// Another one did after that.
    again: bool,
    /// The cache has held the list.
    was_kept: bool,
    /// What walks have cost, while the cache would keep the list.
    walked: u64,
    /// What walks have cost in vain, while it would not.
    lost: u64,
    /// See [`Walk::first`].
    first: EntityLiteralId,
}

/// The [accounts](self) of a store's predicates, as of one epoch of the
/// store (whatever number moves when its contents change).
#[derive(Debug, Default)]
pub(crate) struct ListAccounts {
    epoch: u64,
    accounts: HashMap<PredId, Account>,
}

impl ListAccounts {
    fn account(&mut self, epoch: u64, pred: PredId) -> &mut Account {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.accounts.retain(|_, a| {
                *a = Account {
                    lost: a.lost,
                    ..Account::default()
                };
                a.lost > 0
            });
        }
        self.accounts.entry(pred).or_default()
    }

    /// What `list` costs a reader now, its account being `a`.
    fn now(a: &Account, list: &PairList) -> u64 {
        if list.kept && a.asked && !a.was_kept {
            list.pairs
                .saturating_mul(PAIR_READ_AGAIN_COST.min(list.per_pair))
        } else {
            list.cost()
        }
    }

    /// What `list`, which the cache does not hold, costs a star count that
    /// may look its subjects up instead: what reading it takes the first time
    /// it is asked for; less from then on if it would be kept; and the full
    /// price again if it was kept, and dropped.
    pub(crate) fn price(&mut self, epoch: u64, list: &PairList) -> u64 {
        let a = self.account(epoch, list.pred);
        let price = ListAccounts::now(a, list);
        a.again = a.asked;
        a.asked = true;
        price
    }

    /// Whether the price of the list of `pred` was asked for more than once,
    /// and the cache has not held it.
    pub(crate) fn wanted_again(&mut self, epoch: u64, pred: PredId) -> bool {
        let a = self.account(epoch, pred);
        a.again && !a.was_kept
    }

    /// The walk that a reader of `list`, which the cache does not hold, may
    /// make before it is read; the reader may stop `after` so many entries at
    /// the soonest. There is none over a short list, nor where the reader
    /// wants so much that a lookup for every entry would cost what the list
    /// does.
    pub(crate) fn walk(&mut self, epoch: u64, list: &PairList, after: usize) -> Walk {
        let a = *self.account(epoch, list.pred);
        let price = ListAccounts::now(&a, list);
        let left = price.saturating_sub(if list.kept { a.walked } else { a.lost });
        let worth_it = list.pairs >= WALKED_MIN
            && (list.kept || left >= price / 2)
            && (after as u64).saturating_mul(64) < left;
        Walk {
            first: a.first,
            ..Walk::within(if worth_it { left } else { 0 })
        }
    }

    /// The reader of `walk`, over the subjects of `list`, ended it.
    pub(crate) fn ended(&mut self, epoch: u64, list: &PairList, walk: &Walk) {
        let a = self.account(epoch, list.pred);
        a.first = walk.first;
        if list.kept {
            a.walked = a.walked.saturating_add(walk.spent);
        } else {
            let saved = list.cost().saturating_sub(walk.spent);
            a.lost = a.lost.min(list.cost()).saturating_sub(saved);
        }
    }

    /// `list` is read for the reader of `walk`, which was cut, or never made
    /// a step.
    pub(crate) fn cut(&mut self, epoch: u64, list: &PairList, walk: &Walk) {
        let a = self.account(epoch, list.pred);
        a.first = walk.first;
        if list.kept {
            a.walked = 0;
        } else {
            // (The list may have got shorter since the losses were made.)
            let lost = a.lost.min(list.cost()).saturating_sub(list.cost() / 8);
            a.lost = lost.saturating_add(walk.spent);
        }
    }

    /// The list of `pred` was read: it starts with `first`. The cache has
    /// `kept` it now, or never will.
    pub(crate) fn read(&mut self, epoch: u64, pred: PredId, first: EntityLiteralId, kept: bool) {
        let a = self.account(epoch, pred);
        a.first = first;
        if kept {
            a.was_kept = true;
            a.walked = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: PairList = PairList {
        pred: 7,
        pairs: 5000,
        per_pair: 20,
        kept: true,
    };
    const PRICE: u64 = 100_000;

    fn spent(cost: u64) -> Walk {
        Walk {
            spent: cost,
            ..Walk::within(cost)
        }
    }

    #[test]
    fn a_kept_list_is_read_when_the_walks_have_cost_its_price() {
        let mut a = ListAccounts::default();
        assert_eq!(a.walk(1, &LIST, 1).budget, PRICE);
        a.ended(1, &LIST, &spent(75_000));
        // Whoever walked: the next reader has the rest.
        assert_eq!(a.walk(1, &LIST, 1).budget, 25_000);
        a.ended(1, &LIST, &spent(25_001));
        assert_eq!(a.walk(1, &LIST, 1).budget, 0);
        // Another predicate has an account of its own.
        assert_eq!(a.walk(1, &PairList { pred: 8, ..LIST }, 1).budget, PRICE);
        // Kept, then dropped by the cache: another price's worth of walks.
        a.read(1, LIST.pred, 0, true);
        assert_eq!(a.walk(1, &LIST, 1).budget, PRICE);
        // Where the subjects start is remembered, whoever found out.
        a.ended(
            1,
            &LIST,
            &Walk {
                first: 40,
                ..spent(0)
            },
        );
        assert_eq!(a.walk(1, &LIST, 1).first, 40);
        a.read(1, LIST.pred, 41, false);
        assert_eq!(a.walk(1, &LIST, 1).first, 41);
        // The store changed.
        a.ended(1, &LIST, &spent(PRICE));
        assert_eq!(a.walk(1, &LIST, 1).budget, 0);
        assert_eq!(a.walk(2, &LIST, 1), Walk::within(PRICE));
    }

    /// A star count and a walk go by one price: a count that has asked for
    /// the list makes it cheaper for both, and what walks have cost does not
    /// make it dearer.
    #[test]
    fn star_counts_and_walks_agree_on_the_price() {
        let mut a = ListAccounts::default();
        a.ended(1, &LIST, &spent(45_000));
        assert_eq!(a.price(1, &LIST), PRICE);
        // Asked for once: 8 a pair, for both. The walks have cost more.
        assert_eq!(a.walk(1, &LIST, 1).budget, 0);
        assert!(!a.wanted_again(1, LIST.pred));
        assert_eq!(a.price(1, &LIST), 40_000);
        assert!(a.wanted_again(1, LIST.pred));
        // Dropped after it was kept: the full price again, for both.
        a.read(1, LIST.pred, 0, true);
        assert_eq!(a.price(1, &LIST), PRICE);
        assert_eq!(a.price(1, &LIST), PRICE);
        assert!(!a.wanted_again(1, LIST.pred));
        assert_eq!(a.walk(1, &LIST, 1).budget, PRICE);
        // A list that is not kept never gets cheaper; nor does one that
        // costs less than the lower price.
        let not_kept = PairList {
            kept: false,
            ..LIST
        };
        assert_eq!(a.price(2, &not_kept), PRICE);
        assert_eq!(a.price(2, &not_kept), PRICE);
        let cheap = PairList {
            per_pair: 3,
            ..LIST
        };
        assert_eq!(a.price(3, &cheap), 15_000);
        assert_eq!(a.price(3, &cheap), 15_000);
    }

    #[test]
    fn short_lists_and_greedy_readers_do_not_walk() {
        let mut a = ListAccounts::default();
        let short = PairList {
            pairs: WALKED_MIN - 1,
            ..LIST
        };
        assert_eq!(a.walk(1, &short, 1).budget, 0);
        for kept in [true, false] {
            let list = PairList { kept, ..LIST };
            assert_eq!(a.walk(1, &list, 1562).budget, PRICE);
            assert_eq!(a.walk(1, &list, 1563).budget, 0);
            assert_eq!(a.walk(1, &list, usize::MAX).budget, 0);
        }
    }

    #[test]
    fn walks_in_vain_cost_little_more_than_the_lists_they_ended_in() {
        let list = PairList {
            kept: false,
            ..LIST
        };
        let mut a = ListAccounts::default();
        // Every walk is cut, however far it may go.
        let (mut walked, mut most) = (0, 0f64);
        for scans in 1..=1000u64 {
            let budget = a.walk(1, &list, 1).budget;
            walked += budget;
            a.cut(1, &list, &spent(budget));
            most = most.max(walked as f64 / (scans * PRICE) as f64);
            assert!(walked <= PRICE + scans * PRICE / 8, "{walked} {scans}");
        }
        assert!(most <= 1.0);
        // It is still tried now and then ...
        assert!(walked > 100 * PRICE);
        // ... and as soon as it pays, always.
        while a.walk(1, &list, 1).budget == 0 {
            a.cut(1, &list, &spent(0));
        }
        for _ in 0..4 {
            a.ended(1, &list, &spent(PRICE / 4));
        }
        for _ in 0..100 {
            assert_eq!(a.walk(1, &list, 1).budget, PRICE);
            a.ended(1, &list, &spent(PRICE / 4));
        }
        // A change of the store starts nothing again but the first subject.
        a.cut(
            1,
            &list,
            &Walk {
                first: 40,
                ..spent(PRICE)
            },
        );
        for epoch in 2..6 {
            assert_eq!(a.walk(epoch, &list, 1), Walk::within(0));
            a.cut(epoch, &list, &spent(0));
        }
        assert_eq!(a.walk(6, &list, 1).budget, PRICE / 2);
        // A list that has got shorter owes no more than its price.
        a.cut(6, &list, &spent(PRICE));
        let short = PairList {
            pairs: 2500,
            ..list
        };
        for epoch in 7..11 {
            assert_eq!(a.walk(epoch, &short, 1).budget, 0);
            a.cut(epoch, &short, &spent(0));
        }
        assert_eq!(a.walk(11, &short, 1).budget, PRICE / 4);
        a.ended(11, &short, &spent(0));
        // One in four ends in the list: the others go on, unharmed.
        for round in 0..100 {
            assert_eq!(a.walk(11, &list, 1).budget, PRICE, "{round}");
            a.cut(11, &list, &spent(PRICE));
            while a.walk(11, &list, 1).budget == 0 {
                a.cut(11, &list, &spent(0));
            }
            for _ in 0..3 {
                assert!(a.walk(11, &list, 1).budget >= PRICE / 2);
                a.ended(11, &list, &spent(PRICE / 4));
            }
        }
    }
}
