//! Where the candidates of a substring FILTER come from.
//!
//! `CONTAINS` / `STRSTARTS` / `STRENDS` / a plain `REGEX` with a constant of
//! three bytes or more hold only for terms whose text has every *trigram*
//! (3-byte window) of that constant. The ids of those terms are intersected
//! with the variable's candidate set before the BGP is planned
//! (`Evaluator::prepare_bgp_est`); the FILTER still checks every row. A
//! [`StringIndex`] of the dictionary gives such a list in no time, but the
//! index of a large dictionary takes seconds to build and more memory than the
//! dictionary itself. **The same list** is found by reading the dictionary
//! once, in less than a tenth of the time of a build. So the first questions
//! read the dictionary, and only a dictionary asked for more gets an index.
//!
//! # Sources
//!
//! For a variable with substring constraints, over an in-memory dictionary of
//! at least 65,536 terms, in this order:
//!
//! 1. a list this query was given before (an `EXISTS` is prepared once per
//!    outer row);
//! 2. the index, when there is one for the dictionary as it is now, or a list
//!    kept from an earlier query over the same dictionary state (not for a
//!    set of up to 64 members: testing those is cheaper);
//! 3. the members themselves: a candidate set of up to 4,096 ids is cut by
//!    reading the text of each;
//! 4. nothing, when the plan does not read the variable's set (see below) and
//!    the FILTER has few values to test: a predicate of at most 4,096 triples
//!    binds the variable, or one whose other end is one of a handful of
//!    candidates with no more of them; or the BGP has no solution;
//! 5. an index of an earlier dictionary state, brought up to date;
//! 6. **a scan** of the dictionary, whose list is kept; after three of them
//!    the index is built instead (by the query that asks the fourth question,
//!    which waits for it as every first query did before). A query that finds
//!    another one building it scans.
//!
//! What 3 and 4 test is added up over the query, and (but for what is no more
//! than a handful) over all queries: past a third of the dictionary's terms, a
//! list costs less than going on. The query asks for lists from there on; of
//! all queries only the one that gets there does, and the count starts over. So
//! a small question that is asked for ever gets its list some day, and many
//! different ones an index.
//! A change of the dictionary takes the lists, and of the scans counted only
//! one: to extend an index takes about as long as a scan. So a writer that asks
//! one question after each write never needs an index, and one that asks more
//! gets it after a few writes.
//!
//! A smaller dictionary is indexed by the first query (a few milliseconds),
//! one of less than 64 terms and one on disk have no lists at all.
//!
//! # Same solutions, same order
//!
//! A list is a function of the dictionary's contents and the constant: by scan,
//! by members or by index, the candidates are the same, so the estimates, the
//! plan and the order of the solutions are too. (An index that was extended
//! after terms were freed may list a few freed ids more.) Where the plan does
//! *not* read the variable's set ([`SeedOccurrences::plan_reads`]: a variable
//! of one pattern, nearly always) it is free to be larger, smaller or
//! missing: a candidate set only cuts an unchanged plan's solutions to a
//! subsequence. Only there a list may be left out (4), or hold literals only,
//! because a bare `?v` as first argument is an error for every other term
//! (`Needles::literal`) — two thirds of the text of a typical dictionary need
//! not be read then.
//!
//! # What is kept
//!
//! Per dictionary state, beside the index's slot of a [`Database`](crate::Database)
//! or a read snapshot ([`StringIndexCell`]): at most eight lists of 2 Mi ids
//! (8 MiB) together, none of more than 1 Mi, until an index is there or the
//! dictionary changes. Per query, lists found by a scan only: again eight and
//! 2 Mi ids together.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use memchr::memmem::Finder;

use super::candidates::{sorted_intersect, Needles, SubstringConstraints};
use super::*;
use crate::model::term::KeyParts;
use crate::query::value::is_numeric_or_boolean_datatype;

/// The fewest entities and literals of a dictionary that is read for the
/// first lists; the index of a smaller one is built in a few milliseconds.
const LEAST_TERMS: usize = 1 << 16;
/// The different questions to a dictionary that are answered by a scan each;
/// the next one gets an index. (A build costs what a dozen scans do;
/// this is a compromise with how long the queries wait.)
const SCANS: usize = 3;
/// The largest candidate set that is cut by testing its members.
const FEW_MEMBERS: usize = 4096;
/// A candidate set up to this size is not worth looking a list up for.
const HANDFUL: usize = 64;
/// The most triples whose values are left to the FILTER.
const FEW_TRIPLES: usize = 4096;
/// Counting the triples of one member takes as long as testing the text of so
/// many terms (on RocksDB; less elsewhere).
const COUNT_COST: usize = 16;
/// How much of a term's text is looked at to tell how frequent a trigram is.
const SAMPLE_TEXT: usize = 1024;
/// The most lists kept, for a dictionary state or for a query ...
const KEPT_LISTS: usize = 8;
/// ... the most ids in them together ...
const KEPT_IDS: usize = 2 << 20;
/// ... and the most ids of one that is kept for other queries.
const KEPT_LIST: usize = 1 << 20;

thread_local! {
    /// [`LEAST_TERMS`] and [`SCANS`]; see [`substring_scans_on_this_thread`].
    static WHEN: Cell<(usize, usize)> = const { Cell::new((LEAST_TERMS, SCANS)) };
    /// See [`substring_scans`].
    static STARTED: Cell<u64> = const { Cell::new(0) };
}

/// Let queries on this thread read dictionaries of `least_terms` terms and
/// more for their first substring filters (`usize::MAX`: none, the first
/// filter waits for an index), and build an index after `scans` different ones
/// (`usize::MAX`: never), until the returned guard is dropped. A test hook:
/// small databases take the way of large ones.
#[doc(hidden)]
pub fn substring_scans_on_this_thread(least_terms: usize, scans: usize) -> SubstringScansGuard {
    SubstringScansGuard {
        previous: WHEN.with(|w| w.replace((least_terms, scans))),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous setting of this thread when dropped
/// ([`substring_scans_on_this_thread`]). `!Send`: dropped on another thread it
/// would restore that thread's.
#[doc(hidden)]
#[must_use = "the setting is restored when the guard is dropped"]
pub struct SubstringScansGuard {
    previous: (usize, usize),
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for SubstringScansGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = WHEN.try_with(|w| w.set(previous));
    }
}

/// [`LEAST_TERMS`] and [`SCANS`], or what a test set on this thread.
fn when() -> (usize, usize) {
    WHEN.try_with(Cell::get).unwrap_or((LEAST_TERMS, SCANS))
}

/// How many scans of a dictionary for a substring filter were started on this
/// thread so far. A work counter for tests, as [`string_index_builds`] is.
#[doc(hidden)]
pub fn substring_scans() -> u64 {
    STARTED.with(Cell::get)
}

/// Sorted, distinct ids, shared by whoever keeps them.
pub(crate) type IdList = Arc<Vec<u32>>;

/// What a list was asked for: the ids of the terms whose text has every one of
/// some trigrams.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ListKey {
    /// Sorted, distinct.
    grams: Vec<[u8; 3]>,
    /// Of the literals only.
    literals: bool,
}

impl ListKey {
    fn new(needles: &Needles, literals: bool) -> ListKey {
        let mut grams: Vec<[u8; 3]> = needles
            .texts
            .iter()
            .flat_map(|n| n.as_bytes().windows(3).map(|w| [w[0], w[1], w[2]]))
            .collect();
        grams.sort_unstable();
        grams.dedup();
        ListKey { grams, literals }
    }
}

/// Some lists by what they were asked for; the oldest makes room for the next
/// (at most [`KEPT_LISTS`], of [`KEPT_IDS`] ids together).
#[derive(Clone, Default)]
struct Lists {
    kept: VecDeque<(ListKey, IdList)>,
    ids: usize,
}

impl Lists {
    /// The list of `key`. Where the literals alone would do, the list of all
    /// terms does as well: a BGP whose plan reads the variable's set asks for
    /// that one, and for the literals when it is prepared again, its plan known.
    fn get(&self, key: &ListKey) -> Option<IdList> {
        let serves = |k: &ListKey| k.grams == key.grams && (key.literals || !k.literals);
        let (_, list) = self.kept.iter().find(|(k, _)| serves(k))?;
        Some(Arc::clone(list))
    }

    fn put(&mut self, key: &ListKey, list: &IdList) {
        if list.len() > KEPT_IDS {
            return;
        }
        while self.kept.len() >= KEPT_LISTS || self.ids + list.len() > KEPT_IDS {
            match self.kept.pop_front() {
                Some((_, old)) => self.ids -= old.len(),
                None => break,
            }
        }
        self.ids += list.len();
        self.kept.push_back((key.clone(), Arc::clone(list)));
    }
}

/// The lists found by scans of one dictionary state, kept beside the slot of
/// its index while there is none.
#[derive(Clone, Default)]
pub(crate) struct ScannedLists {
    /// The [`Dictionary::generation`] they are for.
    generation: u64,
    lists: Lists,
    /// The scans whose list was not known when they ended: how many different
    /// questions were asked (and how often one whose list is too long to be
    /// kept). See [`counted`](Self::counted).
    scans: usize,
    /// The terms that queries tested in place of a list since one was last due
    /// for that ([`affords`](Self::affords)).
    tested: u64,
}

impl ScannedLists {
    /// The list of `key` for dictionary state `generation`, if it is kept.
    pub(crate) fn get(&self, generation: u64, key: &ListKey) -> Option<IdList> {
        if self.generation != generation {
            return None;
        }
        self.lists.get(key)
    }

    /// The scans that speak for an index of dictionary state `generation`.
    /// They are counted across the states, but the first scan of each later
    /// state is not: to bring an index up to date takes as long.
    fn counted(&self, generation: u64) -> usize {
        self.scans
            .saturating_sub(usize::from(self.generation != generation))
    }

    /// Whether the dictionary was read so often that the next question, over
    /// its state `generation`, should get an index.
    pub(crate) fn enough(&self, generation: u64) -> bool {
        self.counted(generation) >= when().1
    }

    /// Whether testing `terms` more terms is still cheaper than a list of
    /// `dict`, for all queries together; if so they are counted. If not, a list
    /// is due, and the count starts over: small questions that never end cost
    /// at most twice what the lists for them do.
    pub(crate) fn affords(&mut self, terms: usize, dict: &Dictionary) -> bool {
        self.tested += terms as u64;
        let affords = self.tested <= as_long_as_a_list(dict);
        if !affords {
            self.tested = 0;
        }
        affords
    }

    /// The lists alone: what a snapshot of the dictionary starts with. It
    /// counts for itself (the index it would build is lost with it).
    pub(crate) fn for_a_snapshot(&self) -> ScannedLists {
        ScannedLists {
            scans: 0,
            tested: 0,
            ..self.clone()
        }
    }

    /// A scan of dictionary state `generation` found `list` for `key`. One
    /// that another query found meanwhile is no news.
    pub(crate) fn add(&mut self, generation: u64, key: &ListKey, list: &IdList) {
        self.keep_only(generation);
        self.scans = self.counted(generation);
        self.generation = generation;
        if self.lists.get(key).is_some() {
            return;
        }
        self.scans += 1;
        if list.len() <= KEPT_LIST {
            self.lists.put(key, list);
        }
    }

    /// Drop the lists of a state other than `generation`.
    pub(crate) fn keep_only(&mut self, generation: u64) {
        if self.generation != generation {
            self.lists = Lists::default();
        }
    }

    /// There is an index: forget the lists, and the count.
    pub(crate) fn clear(&mut self) {
        *self = ScannedLists::default();
    }

    /// The lists kept and the scans counted.
    #[cfg(test)]
    pub(crate) fn seen(&self) -> (usize, usize) {
        (self.lists.kept.len(), self.scans)
    }
}

/// Where a database or a read snapshot keeps the substring index of its
/// dictionary and the lists found without one. `dict` is that dictionary, as
/// the asking query sees it.
pub(crate) trait SubstringSource {
    /// The index of `dict`, if it is there: nothing is built or refreshed.
    fn current_index(&self, dict: &Dictionary) -> Option<Arc<StringIndex>>;

    /// The list a query over `dict` found for `key` before, if it is kept.
    fn kept_list(&self, dict: &Dictionary, key: &ListKey) -> Option<IdList>;

    /// Whether the next question over `dict` should have an index: there is
    /// one, of this state or of an earlier one to bring up to date, or enough
    /// was asked.
    fn wants_index(&self, dict: &Dictionary) -> bool;

    /// The index of `dict`, built or brought up to date if need be: `None`
    /// when another query is at it, or `cancel` was raised.
    fn index(&self, dict: &Dictionary, cancel: Option<&AtomicBool>) -> Option<Arc<StringIndex>>;

    /// Keep the `list` a scan of `dict` found for `key`.
    fn keep_list(&self, dict: &Dictionary, key: &ListKey, list: &IdList);

    /// Whether a query may test `terms` terms in place of a list, given what
    /// the ones before it tested ([`ScannedLists::affords`]).
    fn affords(&self, terms: usize, dict: &Dictionary) -> bool;
}

impl SubstringSource for StringIndexCell {
    fn current_index(&self, dict: &Dictionary) -> Option<Arc<StringIndex>> {
        match &self.lock().entry {
            Some((generation, index)) if *generation == dict.generation() => index.clone(),
            _ => None,
        }
    }

    fn kept_list(&self, dict: &Dictionary, key: &ListKey) -> Option<IdList> {
        self.lock().scanned.get(dict.generation(), key)
    }

    fn wants_index(&self, dict: &Dictionary) -> bool {
        let generation = dict.generation();
        let slot = self.lock();
        let there = slot.entry.as_ref().is_some_and(|(g, _)| *g == generation);
        there || slot.scanned.enough(generation)
    }

    fn index(&self, dict: &Dictionary, cancel: Option<&AtomicBool>) -> Option<Arc<StringIndex>> {
        self.get(dict, cancel)
    }

    fn keep_list(&self, dict: &Dictionary, key: &ListKey, list: &IdList) {
        let generation = dict.generation();
        let mut slot = self.lock();
        if slot.entry.as_ref().is_none_or(|(g, _)| *g != generation) {
            slot.scanned.add(generation, key, list);
        }
    }

    fn affords(&self, terms: usize, dict: &Dictionary) -> bool {
        self.lock().scanned.affords(terms, dict)
    }
}

/// How many terms can be tested one by one, each looked up by its id, in the
/// time of a list of `dict`.
fn as_long_as_a_list(dict: &Dictionary) -> u64 {
    (dict.entity_num() + dict.literal_num()) as u64 / 3
}

/// What one query remembers for its substring filters, shared with its `GRAPH`
/// sub-evaluators.
#[derive(Default)]
pub(super) struct SubstringMemo {
    /// The lists it was given that did not come from an index.
    lists: RefCell<Lists>,
    /// The members of candidate sets it tested, and the triples it left to
    /// the FILTER.
    tested: Cell<u64>,
}

impl SubstringMemo {
    /// Whether testing `terms` more terms is still cheaper than a list of
    /// `dict`, for this query and (a handful apart, which is as cheap as asking
    /// for a list at hand) for all of `source`; if so they are counted.
    fn affords(&self, terms: usize, dict: &Dictionary, source: &dyn SubstringSource) -> bool {
        let sum = self.tested.get().saturating_add(terms as u64);
        if sum > as_long_as_a_list(dict) || terms > HANDFUL && !source.affords(terms, dict) {
            return false;
        }
        self.tested.set(sum);
        true
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Take the lists of substring filters from `source`, which belongs to
    /// this evaluator's dictionary (instead of an index of
    /// [`EvalProviders::string_index`], which then serves small dictionaries
    /// only). Without one, the evaluator keeps its own for the query.
    pub(crate) fn with_substrings(mut self, source: &'a dyn SubstringSource) -> Evaluator<'a, S> {
        self.substrings = Some(source);
        self
    }

    /// Cut the candidate sets of the variables with substring `constraints`
    /// to the terms they can hold for, or give them one (see the
    /// [module docs](self)). `fixed`: the BGP's plan is known already.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn refine_with_substring_filters(
        &self,
        cand: &mut Candidates,
        constraints: &SubstringConstraints,
        tps: &[TriplePattern],
        layout: &VarLayout,
        estimates: &FilterEstimates,
        plans: &[PatPlan],
        fixed: bool,
    ) {
        if constraints.is_empty() {
            return;
        }
        if !self.reads_dictionary() {
            if let Some(index) = self.string_index() {
                candidates::refine_with_substrings(cand, constraints, plans, |v, needles, cand| {
                    Some(cut(cand.get(&v), Arc::new(index_list(&index, needles))))
                });
            }
            return;
        }
        let mut occurrences = None;
        candidates::refine_with_substrings(cand, constraints, plans, |var, needles, cand| {
            let read = !fixed
                && occurrences
                    .get_or_insert_with(|| SeedOccurrences::new(tps, layout, estimates))
                    .plan_reads(var);
            self.substring_candidates(var, needles, cand, read, plans)
        });
    }

    /// Whether the lists of substring filters come from a [`SubstringSource`]
    /// and scans of the dictionary: it is in memory and large enough, and no
    /// caller gave an index.
    fn reads_dictionary(&self) -> bool {
        !self.string_index_tried.get()
            && (self.substrings.is_some() || self.string_index_provider.is_none())
            && !self.dict.is_disk_backed()
            && self.dict.entity_num() + self.dict.literal_num()
                >= when().0.max(STRING_INDEX_MIN_ENTRIES)
    }

    /// The candidate set of `var` under `needles`, given the sets so far;
    /// `None`: as it is. `read`: the plan can depend on it.
    fn substring_candidates(
        &self,
        var: usize,
        needles: &Needles,
        cand: &Candidates,
        read: bool,
        plans: &[PatPlan],
    ) -> Option<IdList> {
        let own: &dyn SubstringSource = &*self.own_substrings;
        let source = self.substrings.unwrap_or(own);
        let memo = &*self.substring_memo;
        let key = ListKey::new(needles, needles.literal && !read);
        let set = cand.get(&var);

        let known = memo.lists.borrow().get(&key);
        if let Some(list) = known {
            return Some(cut(set, list));
        }
        if set.is_none_or(|s| s.len() > HANDFUL) {
            if let Some(index) = source.current_index(self.dict) {
                return Some(cut(set, Arc::new(index_list(&index, needles))));
            }
            if let Some(list) = source.kept_list(self.dict, &key) {
                memo.lists.borrow_mut().put(&key, &list);
                return Some(cut(set, list));
            }
        }
        if let Some(set) = set.filter(|s| s.len() <= FEW_MEMBERS) {
            // (Where there is an index, only a handful comes here, and what it
            // saves is a look-up as long as the list.)
            if memo.affords(set.len(), self.dict, source)
                || set.len() <= HANDFUL && source.current_index(self.dict).is_some()
            {
                return self.tested_members(set, key);
            }
        } else if !read {
            // There is no solution, or few values to test.
            if cand.values().any(|set| set.is_empty())
                || self
                    .few_values(var, cand, plans)
                    .is_some_and(|cost| memo.affords(cost, self.dict, source))
            {
                return None;
            }
        }
        let list = self.substring_list(source, &key, needles)?;
        Some(cut(set, list))
    }

    /// The members of `set` that `key` asks for, by their texts. `None` when
    /// the query was cancelled.
    fn tested_members(&self, set: &[u32], key: ListKey) -> Option<IdList> {
        self.bump(|s| s.substring_members += set.len() as u64);
        let grams = Trigrams::new(key.grams);
        let mut kept = Vec::new();
        for part in set.chunks(STRING_INDEX_POLL) {
            if self.cancelled() {
                return None;
            }
            kept.extend(part.iter().copied().filter(|&id| {
                !(key.literals && is_entity_id(id))
                    && self.dict.term(id).is_some_and(|k| grams.hold_for(&k))
            }));
        }
        Some(Arc::new(kept))
    }

    /// What it costs, in tests of a term, to leave the values of `var` to the
    /// FILTER, if they are few: some pattern gives it at most [`FEW_TRIPLES`],
    /// because its predicate has no more, or the other end is one of a
    /// [`HANDFUL`] of candidates that have no more of them.
    fn few_values(&self, var: usize, cand: &Candidates, plans: &[PatPlan]) -> Option<usize> {
        let is_var = |slot: &Slot| matches!(slot, Slot::Var(v) if *v == var);
        let binding = || {
            plans.iter().filter_map(|plan| match plan.p {
                Slot::Const(p) if is_var(&plan.o) => Some((p, &plan.s, true)),
                Slot::Const(p) if is_var(&plan.s) => Some((p, &plan.o, false)),
                _ => None,
            })
        };
        let all = binding().map(|(p, ..)| self.store.pred_card(p)).min()?;
        if all <= FEW_TRIPLES {
            return Some(all.max(1));
        }
        binding().find_map(|(p, other, objects)| {
            let Slot::Var(other) = other else { return None };
            let members = cand.get(other).filter(|m| m.len() <= HANDFUL)?;
            let mut triples = 0;
            for &member in members.iter() {
                let left = FEW_TRIPLES - triples;
                // (A store that cannot count within a bound is not asked.)
                let n = if objects {
                    self.store.count_o_by_sp_within(member, p, left as u64)
                } else {
                    self.store.count_s_by_po_within(p, member, left as u64)
                }? as usize;
                if n > left {
                    return None;
                }
                triples += n;
            }
            Some(members.len() * COUNT_COST + triples)
        })
    }

    /// The list of `key`, the trigrams of `needles`, that neither the query
    /// nor `source` has at hand: from an index where one is due, else by a
    /// scan. `None` when the query was cancelled.
    fn substring_list(
        &self,
        source: &dyn SubstringSource,
        key: &ListKey,
        needles: &Needles,
    ) -> Option<IdList> {
        let cancel = self.cancel.as_deref();
        if let Some(list) = source.kept_list(self.dict, key) {
            self.substring_memo.lists.borrow_mut().put(key, &list);
            return Some(list);
        }
        if source.wants_index(self.dict) {
            if let Some(index) = source.index(self.dict, cancel) {
                return Some(Arc::new(index_list(&index, needles)));
            }
        }
        self.bump(|s| s.substring_scans += 1);
        // A cancelled scan gives none: the query's own next check stops it.
        let list = Arc::new(scan_dictionary(self.dict, key, cancel).ok()?);
        source.keep_list(self.dict, key, &list);
        self.substring_memo.lists.borrow_mut().put(key, &list);
        Some(list)
    }
}

/// The members of `set` in `list`, or `list` where there is no set.
fn cut(set: Option<&IdList>, list: IdList) -> IdList {
    match set {
        Some(set) => Arc::new(sorted_intersect(set, &list)),
        None => list,
    }
}

/// The ids `index` lists for all of `needles` (every one is mandatory).
fn index_list(index: &StringIndex, needles: &Needles) -> Vec<u32> {
    let mut set: Option<Vec<u32>> = None;
    for needle in &needles.texts {
        let list = index.contains_candidates(needle);
        set = Some(match set {
            None => list,
            Some(set) => sorted_intersect(&set, &list),
        });
        if set.as_deref().is_some_and(<[u32]>::is_empty) {
            break;
        }
    }
    set.unwrap_or_default()
}

/// The ids of the terms of the in-memory dictionary `dict` that `key` asks
/// for, ascending: exactly those an index of `dict`
/// ([`dictionary_string_index`]) lists for its trigrams. Every string is read
/// once. A raised `cancel` ends it with [`GStoreError::Cancelled`] (checked
/// every [`STRING_INDEX_POLL`] terms, as a build does).
fn scan_dictionary(
    dict: &Dictionary,
    key: &ListKey,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>> {
    STARTED.with(|s| s.set(s.get().wrapping_add(1)));
    string_index::poll(cancel)?;
    let spaces = [Space::Entity, Space::Literal];
    let mut out = Vec::new();
    for space in &spaces[usize::from(key.literals)..] {
        let grams = Trigrams::rarest_first(key.grams.clone(), dict, *space);
        let mut walked = 0usize;
        let mut stopped = None;
        // In memory: cannot fail.
        let _ = dict.for_each_term(*space, space.first_id(), |id, term| {
            walked += 1;
            if walked.is_multiple_of(STRING_INDEX_POLL) {
                if let Err(e) = string_index::poll(cancel) {
                    stopped = Some(e);
                    return ControlFlow::Break(());
                }
            }
            if grams.hold_for(term) {
                out.push(id);
            }
            ControlFlow::Continue(())
        });
        if let Some(e) = stopped {
            return Err(e);
        }
    }
    string_index::poll(cancel)?;
    // (It may be kept: [`KEPT_IDS`] counts ids, not the room left for more.)
    out.shrink_to_fit();
    Ok(out)
}

/// Some trigrams, to be looked for in the texts a term is indexed under
/// ([`substring_forms`]), one pass over a text for each of the first few.
struct Trigrams {
    /// Never empty.
    grams: Vec<[u8; 3]>,
    /// The first [`PASSES`](Self::PASSES) of them, ready to be looked for.
    finders: Vec<Finder<'static>>,
    /// The place of each in `grams`, when they are more than
    /// [`PASSES`](Self::PASSES).
    places: HashMap<[u8; 3], usize, FxBuildHasher>,
    /// Some of them could be in the canonical form of a number or a boolean.
    numeric: bool,
}

impl Trigrams {
    /// The most trigrams looked for one by one; a long text is searched for
    /// more of them in one pass that looks each of its windows up.
    const PASSES: usize = 12;
    /// The most terms of a sample.
    const SAMPLE: u32 = 1024;

    fn new(grams: Vec<[u8; 3]>) -> Trigrams {
        let places = if grams.len() > Self::PASSES {
            grams.iter().enumerate().map(|(i, &g)| (g, i)).collect()
        } else {
            HashMap::default()
        };
        let looked_for = grams.iter().take(Self::PASSES);
        Trigrams {
            numeric: grams.iter().any(in_number),
            finders: looked_for.map(|g| Finder::new(g).into_owned()).collect(),
            places,
            grams,
        }
    }

    /// The trigrams with the one fewest terms of `space` have first, by a
    /// sample: nearly every term is ruled out by it alone.
    fn rarest_first(mut grams: Vec<[u8; 3]>, dict: &Dictionary, space: Space) -> Trigrams {
        // (Of a very long constant only the first ones are compared.)
        let mut seen: Vec<(u32, [u8; 3])> = grams.iter().take(64).map(|&gram| (0, gram)).collect();
        let compared: Vec<[u8; 3]> = seen.iter().map(|&(_, gram)| gram).collect();
        let finders: Vec<Finder> = compared.iter().map(Finder::new).collect();
        let (first, limit) = (space.first_id(), dict.id_limit(space));
        let step = limit.saturating_sub(first).div_ceil(Self::SAMPLE).max(1);
        for id in (first..limit).step_by(step as usize) {
            let Some(term) = dict.resolve(space, id) else {
                continue;
            };
            let (text, _) = substring_forms(&term);
            let text = &text.as_bytes()[..text.len().min(SAMPLE_TEXT)];
            for ((n, _), finder) in seen.iter_mut().zip(&finders) {
                *n += u32::from(finder.find(text).is_some());
            }
        }
        seen.sort_unstable();
        for (at, (_, gram)) in grams.iter_mut().zip(seen) {
            *at = gram;
        }
        Trigrams::new(grams)
    }

    /// Whether the term of dictionary key `key` has each trigram in one of its
    /// [`substring_forms`], read in the key itself wherever it can be.
    fn hold_for(&self, key: &str) -> bool {
        if self.finders[0].find(key.as_bytes()).is_none() && !self.can_hide(key) {
            return false;
        }
        match KeyParts::of(key) {
            Some(KeyParts::Iri(text) | KeyParts::Blank(text)) => self.in_texts(&[text]),
            Some(KeyParts::Literal {
                value, datatype, ..
            }) => {
                if self.in_texts(&[value]) {
                    return true;
                }
                // Only a number and a boolean have a canonical form apart from
                // their own; it is worth making if all it could lack are there.
                let elsewhere = |(gram, finder): (&[u8; 3], &Finder)| {
                    in_number(gram) || finder.find(value.as_bytes()).is_some()
                };
                let Some(datatype) = datatype.filter(|_| self.numeric) else {
                    return false;
                };
                self.grams.iter().zip(&self.finders).all(elsewhere)
                    && may_differ(value, datatype)
                    && self.in_texts(&[value, &Value::from_typed(value, datatype).lexical()])
            }
            // Written with escapes, or damaged.
            None => match substring_forms(key) {
                (text, None) => self.in_texts(&[&text]),
                (text, Some(own)) => self.in_texts(&[&text, &own]),
            },
        }
    }

    /// Whether a text of the term may have a trigram that its `key` does not
    /// have: the key escapes a character, or the term is a number or boolean
    /// (whose canonical form may differ).
    fn can_hide(&self, key: &str) -> bool {
        key.starts_with('"')
            && (memchr::memchr(b'\\', key.as_bytes()).is_some()
                || key.ends_with('>') && in_number(&self.grams[0]))
    }

    /// Whether every trigram is in one of `texts`.
    fn in_texts(&self, texts: &[&str]) -> bool {
        let in_one = |f: &Finder| texts.iter().any(|t| f.find(t.as_bytes()).is_some());
        let first_ones = || self.finders.iter().all(in_one);
        if self.places.is_empty() {
            return first_ones();
        }
        // (A text has fewer trigrams than bytes.)
        if texts.iter().map(|t| t.len()).sum::<usize>() < self.grams.len() || !first_ones() {
            return false;
        }
        let mut missing = self.grams.len();
        let mut found = vec![false; missing];
        for text in texts {
            for w in text.as_bytes().windows(3) {
                if let Some(&at) = self.places.get(&[w[0], w[1], w[2]]) {
                    if !std::mem::replace(&mut found[at], true) {
                        missing -= 1;
                        if missing == 0 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// Whether the canonical form ([`Value::lexical`]) of the literal `value` can
/// have a trigram that `value` itself does not have. Only that of a number or a
/// boolean can, and hardly ever that of a number in
/// [plain digits](in_plain_digits), which is told without parsing it.
fn may_differ(value: &str, datatype: &str) -> bool {
    match datatype {
        xsd::BOOLEAN => true,
        // (A whole number gets a `.0`.)
        xsd::DOUBLE => !value.contains('.') || !in_plain_digits(value, 15),
        XSD_FLOAT => !in_plain_digits(value, 6),
        _ => !in_plain_digits(value, 30) && is_numeric_or_boolean_datatype(datatype),
    }
}

/// Whether `value` is written like nearly every number is: `12`, `-7`, `5.50`,
/// `007`, with at most `most` digits. When its datatype holds that many digits
/// exactly, the canonical form is `value` itself without some zeros at its
/// ends, so a piece of it.
fn in_plain_digits(value: &str, most: usize) -> bool {
    let magnitude = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = match magnitude.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (magnitude, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && fraction.is_none_or(digits)
        && whole.len() + fraction.map_or(0, str::len) <= most
        // (Behind a sign, a zero that goes leaves a piece that was not there.)
        && (magnitude.len() == value.len() || !whole.starts_with('0'))
}

/// Whether every byte of `gram` occurs in the canonical forms of numbers and
/// booleans ([`Value::lexical`]): digits, signs, a point, an exponent, `INF`,
/// `NaN`, `true`, `false`.
fn in_number(gram: &[u8; 3]) -> bool {
    gram.iter()
        .all(|b| b.is_ascii_digit() || b"+-.eEINFNatrufls".contains(b))
}

#[cfg(test)]
#[path = "substrings_tests.rs"]
mod tests;
