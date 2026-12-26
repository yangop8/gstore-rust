//! What a predicate's pair list costs the readers that could do without it,
//! and when one of them reads it — for the stores that have to read and sort
//! a whole predicate before its first pair (the on-disk ones).
//!
//! Two kinds of reader can do without the list:
//!
//! * One that knows the subjects it needs, or can walk the predicate by
//!   object. It is told the price
//!   ([`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost)),
//!   and reads the list where doing without it would cost more. Else it says
//!   what that has cost
//!   ([`TripleSource::note_lookups`](super::TripleSource::note_lookups)). On
//!   RocksDB that pays for the list in the end; on the on-disk store, whose
//!   look-ups are quick, for three fifths of it: a reader that would spend
//!   less than the rest on doing without it leaves it alone, until all of them
//!   have spent so much that they [make it in pieces](super::list_cache).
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
//! * A list that the store would *keep* costs its readers once, and what they
//!   pay to do without it is *rent*: a price they would not have paid again.
//!   So the rent is added up, whoever paid it, and when it comes to the price
//!   of the list, the next reader that would pay more than a small part of that
//!   reads the list: twice its price, once. (The sums are with the lists, see
//!   [`list_cache`](super::list_cache), where it is decided what is kept, and
//!   when a list is made in pieces in place of that: then they spend about
//!   two and a half times the price more until it is there.)
//!   A change of the store takes the list from memory, and starts the sum
//!   again. Where that happens each time before a second scan, and each scan
//!   ends in the list, only the first two walk: a walk that was cut is a loss,
//!   as below, and none starts while these stand above the price of the list.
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
    /// What its readers still have to pay for doing without it before it is
    /// read, and kept: a part of its cost, or all. `None`: it would not be kept.
    pub(crate) due: Option<u64>,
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

/// What the walks over one predicate have found out.
#[derive(Debug, Default, Clone, Copy)]
struct Account {
    /// What walks have cost in vain, less what others have saved: since the
    /// store was opened.
    lost: u64,
    /// See [`Walk::first`]: since the store changed.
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
                a.first = 0;
                a.lost > 0
            });
        }
        self.accounts.entry(pred).or_default()
    }

    /// The walk that a reader of `list`, which the cache does not hold, may
    /// make before it is read; the reader may stop `after` so many entries at
    /// the soonest. There is none over a short list, nor where the reader
    /// wants so much that a lookup for every entry would cost what the list
    /// does.
    pub(crate) fn walk(&mut self, epoch: u64, list: &PairList, after: usize) -> Walk {
        let a = *self.account(epoch, list.pred);
        let price = list.cost();
        let (left, promising) = match list.due {
            Some(due) => (due, a.lost <= price),
            None => (price.saturating_sub(a.lost), a.lost <= price - price / 2),
        };
        let worth_it =
            list.pairs >= WALKED_MIN && promising && (after as u64).saturating_mul(64) < left;
        Walk {
            first: a.first,
            ..Walk::within(if worth_it { left } else { 0 })
        }
    }

    /// The reader of `walk`, over the subjects of `list`, ended it.
    pub(crate) fn ended(&mut self, epoch: u64, list: &PairList, walk: &Walk) {
        let a = self.account(epoch, list.pred);
        a.first = walk.first;
        let saved = list.cost().saturating_sub(walk.spent);
        a.lost = a.lost.min(most_lost(list)).saturating_sub(saved);
    }

    /// `list` is read for the reader of `walk`, which was cut, or never made
    /// a step.
    pub(crate) fn cut(&mut self, epoch: u64, list: &PairList, walk: &Walk) {
        let a = self.account(epoch, list.pred);
        a.first = walk.first;
        // (The list may have got shorter since the losses were made.)
        let lost = a.lost.min(most_lost(list));
        let lost = lost.saturating_sub(list.cost() / 8);
        a.lost = lost.saturating_add(walk.spent);
    }

    /// The list of `pred` was read: it starts with `first`.
    pub(crate) fn read(&mut self, epoch: u64, pred: PredId, first: EntityLiteralId) {
        self.account(epoch, pred).first = first;
    }
}

/// The most that walks over `list` can have lost: with that none starts, and
/// one more would not have.
fn most_lost(list: &PairList) -> u64 {
    let times = if list.due.is_some() { 2 } else { 1 };
    list.cost().saturating_mul(times)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: PairList = PairList {
        pred: 7,
        pairs: 5000,
        per_pair: 20,
        due: Some(PRICE),
    };
    const PRICE: u64 = 100_000;

    fn spent(cost: u64) -> Walk {
        Walk {
            spent: cost,
            ..Walk::within(cost)
        }
    }

    /// A walk over a list that would be kept may cost what is still due for it,
    /// and loses nothing.
    #[test]
    fn a_kept_list_is_walked_for_what_is_due() {
        let mut a = ListAccounts::default();
        for due in [PRICE, 25_000, 100, 0] {
            let list = PairList {
                due: Some(due),
                ..LIST
            };
            let most = if due > 64 { due } else { 0 };
            assert_eq!(a.walk(1, &list, 1), Walk::within(most));
            a.ended(1, &list, &spent(due / 2));
        }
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
        a.read(1, LIST.pred, 41);
        assert_eq!(a.walk(1, &LIST, 1).first, 41);
        // Another predicate has an account of its own.
        let other = PairList { pred: 8, ..LIST };
        assert_eq!(a.walk(1, &other, 1), Walk::within(PRICE));
        // The store changed.
        assert_eq!(a.walk(2, &LIST, 1), Walk::within(PRICE));
    }

    /// The store changes before each scan, and each scan goes on to the end of
    /// the list: the walks before it cost an eighth of what the lists do, once
    /// two have. As long as it is only some of them, the others walk.
    #[test]
    fn walks_over_a_list_that_never_stays_are_given_up() {
        let mut a = ListAccounts::default();
        let mut walked = 0;
        for epoch in 1..=100 {
            let walk = a.walk(epoch, &LIST, 1);
            walked += walk.budget;
            assert!(walked <= 2 * PRICE + epoch * PRICE / 8, "{walked}, {epoch}");
            a.cut(epoch, &LIST, &spent(walk.budget));
        }
        assert!(walked > 5 * PRICE, "it is still tried now and then");
        let mut a = ListAccounts::default();
        for epoch in 1..100 {
            assert_eq!(a.walk(epoch, &LIST, 1).budget, PRICE);
            match epoch % 2 {
                0 => a.cut(epoch, &LIST, &spent(PRICE)),
                _ => a.ended(epoch, &LIST, &spent(PRICE / 100)),
            }
        }
    }

    #[test]
    fn short_lists_and_greedy_readers_do_not_walk() {
        let mut a = ListAccounts::default();
        let short = PairList {
            pairs: WALKED_MIN - 1,
            ..LIST
        };
        assert_eq!(a.walk(1, &short, 1).budget, 0);
        for due in [Some(PRICE), None] {
            let list = PairList { due, ..LIST };
            assert_eq!(a.walk(1, &list, 1562).budget, PRICE);
            assert_eq!(a.walk(1, &list, 1563).budget, 0);
            assert_eq!(a.walk(1, &list, usize::MAX).budget, 0);
        }
    }

    #[test]
    fn walks_in_vain_cost_little_more_than_the_lists_they_ended_in() {
        let list = PairList { due: None, ..LIST };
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
