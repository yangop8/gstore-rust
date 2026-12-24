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
//! 4. nothing, when the variable is bound by a predicate of at most 4,096
//!    triples and the plan does not read its set (see below): the FILTER tests
//!    those few;
//! 5. an index of an earlier dictionary state, brought up to date;
//! 6. **a scan** of the dictionary, whose list is kept; after three different
//!    questions to one dictionary state, the index is built instead (by the
//!    query that asks the fourth, which waits for it as every first query
//!    did before). A query that finds another one building it scans.
//!
//! What 3 and 4 read is added up over the query: past a third of the
//! dictionary's terms, a list costs less than going on, and they stop.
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

use super::candidates::{sorted_intersect, Needles, SubstringConstraints};
use super::*;
use crate::model::term::KeyParts;
use crate::query::value::is_numeric_or_boolean_datatype;

/// The fewest entities and literals of a dictionary that is read for the
/// first lists; the index of a smaller one is built in a few milliseconds.
const LEAST_TERMS: usize = 1 << 16;
/// The different questions to one dictionary state that are answered by a scan
/// each; the next one gets an index. (A build costs what a dozen scans do;
/// this is a compromise with how long the queries wait.)
const SCANS: usize = 3;
/// The largest candidate set that is cut by testing its members.
const FEW_MEMBERS: usize = 4096;
/// A candidate set up to this size is not worth looking a list up for.
const HANDFUL: usize = 64;
/// The most triples of a predicate whose values are left to the FILTER.
const SMALL_PREDICATE: usize = 4096;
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
    fn get(&self, key: &ListKey) -> Option<IdList> {
        let (_, list) = self.kept.iter().find(|(k, _)| k == key)?;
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
    /// kept).
    scans: usize,
}

impl ScannedLists {
    /// The list of `key` for dictionary state `generation`, if it is kept.
    pub(crate) fn get(&self, generation: u64, key: &ListKey) -> Option<IdList> {
        if self.generation != generation {
            return None;
        }
        self.lists.get(key)
    }

    /// Whether so much was asked of dictionary state `generation` that the
    /// next question should get an index.
    pub(crate) fn enough(&self, generation: u64) -> bool {
        self.generation == generation && self.scans >= when().1
    }

    /// A scan of dictionary state `generation` found `list` for `key`. One
    /// that another query found meanwhile is no news.
    pub(crate) fn add(&mut self, generation: u64, key: &ListKey, list: &IdList) {
        if self.generation != generation {
            *self = ScannedLists {
                generation,
                ..ScannedLists::default()
            };
        }
        if self.lists.get(key).is_some() {
            return;
        }
        self.scans += 1;
        if list.len() <= KEPT_LIST {
            self.lists.put(key, list);
        }
    }

    /// Drop what is kept for a state other than `generation`.
    pub(crate) fn keep_only(&mut self, generation: u64) {
        if self.generation != generation {
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = ScannedLists::default();
    }

    /// The lists kept and the scans counted, for the state they are for.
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
}

/// What one query remembers for its substring filters, shared with its `GRAPH`
/// sub-evaluators.
#[derive(Default)]
pub(super) struct SubstringMemo {
    /// The lists it was given that did not come from an index.
    lists: RefCell<Lists>,
    /// The members of candidate sets it tested, and the triples of small
    /// predicates it left to the FILTER.
    tested: Cell<u64>,
}

impl SubstringMemo {
    /// Whether testing `terms` more terms is still cheaper than a list of
    /// `dict`; if so they are counted.
    fn affords(&self, terms: usize, dict: &Dictionary) -> bool {
        let live = (dict.entity_num() + dict.literal_num()) as u64;
        let sum = self.tested.get().saturating_add(terms as u64);
        if sum > live / 3 {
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
                candidates::refine_with_substrings(cand, constraints, plans, |_, needles, set| {
                    Some(cut(set, Arc::new(index_list(&index, needles))))
                });
            }
            return;
        }
        let mut occurrences = None;
        candidates::refine_with_substrings(cand, constraints, plans, |var, needles, set| {
            let read = !fixed
                && occurrences
                    .get_or_insert_with(|| SeedOccurrences::new(tps, layout, estimates))
                    .plan_reads(var);
            self.substring_candidates(var, needles, set, read, plans)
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

    /// The candidate set of `var`, which had `set`, under `needles`; `None`:
    /// as it is. `read`: the plan can depend on it.
    fn substring_candidates(
        &self,
        var: usize,
        needles: &Needles,
        set: Option<&IdList>,
        read: bool,
        plans: &[PatPlan],
    ) -> Option<IdList> {
        let own: &dyn SubstringSource = &*self.own_substrings;
        let source = self.substrings.unwrap_or(own);
        let memo = &*self.substring_memo;
        let key = ListKey::new(needles, needles.literal && !read);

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
            if memo.affords(set.len(), self.dict) {
                self.bump(|s| s.substring_members += set.len() as u64);
                let grams = Trigrams::new(key.grams);
                let holds = |id: &u32| {
                    let term = |id| self.dict.term(id).is_some_and(|k| grams.hold_for(&k));
                    !(key.literals && is_entity_id(*id)) && term(*id)
                };
                return Some(Arc::new(set.iter().copied().filter(holds).collect()));
            }
        } else if !read {
            let small = self.smallest_predicate(var, plans);
            if small.is_some_and(|n| memo.affords(n.max(1), self.dict)) {
                return None;
            }
        }
        let list = self.substring_list(source, &key, needles)?;
        Some(cut(set, list))
    }

    /// The triples of the smallest predicate that binds `var` in `plans`, if
    /// they are few.
    fn smallest_predicate(&self, var: usize, plans: &[PatPlan]) -> Option<usize> {
        let binds = |slot: &Slot| matches!(slot, Slot::Var(v) if *v == var);
        plans
            .iter()
            .filter(|plan| binds(&plan.s) || binds(&plan.o))
            .filter_map(|plan| match plan.p {
                Slot::Const(p) => Some(self.store.pred_card(p)),
                Slot::Var(_) => None,
            })
            .min()
            .filter(|&n| n <= SMALL_PREDICATE)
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
    Ok(out)
}

/// Some trigrams, to be looked for in the texts a term is indexed under
/// ([`substring_forms`]), one pass over a text for each of the first few.
struct Trigrams {
    /// Never empty.
    grams: Vec<[u8; 3]>,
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
    /// The terms of a sample.
    const SAMPLE: u32 = 1024;

    fn new(grams: Vec<[u8; 3]>) -> Trigrams {
        let places = if grams.len() > Self::PASSES {
            grams.iter().enumerate().map(|(i, &g)| (g, i)).collect()
        } else {
            HashMap::default()
        };
        Trigrams {
            numeric: grams.iter().any(in_number),
            places,
            grams,
        }
    }

    /// The trigrams with the one fewest terms of `space` have first, by a
    /// sample: nearly every term is ruled out by it alone.
    fn rarest_first(mut grams: Vec<[u8; 3]>, dict: &Dictionary, space: Space) -> Trigrams {
        // (Of a very long constant only the first ones are compared.)
        let mut seen: Vec<(u32, [u8; 3])> = grams.iter().take(64).map(|&gram| (0, gram)).collect();
        let (first, limit) = (space.first_id(), dict.id_limit(space));
        let step = (limit.saturating_sub(first) / Self::SAMPLE).max(1);
        for id in (first..limit).step_by(step as usize) {
            let Some(term) = dict.resolve(space, id) else {
                continue;
            };
            let (text, _) = substring_forms(&term);
            for (n, gram) in &mut seen {
                *n += u32::from(has_trigram(text.as_bytes(), *gram));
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
        let first = self.grams[0];
        if !has_trigram(key.as_bytes(), first) && !self.can_hide(key) {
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
                let elsewhere =
                    |gram: &[u8; 3]| in_number(gram) || has_trigram(value.as_bytes(), *gram);
                self.numeric
                    && datatype.is_some_and(is_numeric_or_boolean_datatype)
                    && self.grams.iter().take(Self::PASSES).all(elsewhere)
                    && Value::from_dict_key(key)
                        .is_some_and(|v| self.in_texts(&[value, &v.lexical()]))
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
                || self.numeric && key.ends_with('>') && in_number(&self.grams[0]))
    }

    /// Whether every trigram is in one of `texts`.
    fn in_texts(&self, texts: &[&str]) -> bool {
        let in_one = |gram: &[u8; 3]| texts.iter().any(|t| has_trigram(t.as_bytes(), *gram));
        if self.places.is_empty() {
            return self.grams.iter().all(in_one);
        }
        // (A text has fewer trigrams than bytes.)
        if texts.iter().map(|t| t.len()).sum::<usize>() < self.grams.len()
            || !self.grams[..Self::PASSES].iter().all(in_one)
        {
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

/// Whether every byte of `gram` occurs in the canonical forms of numbers and
/// booleans ([`Value::lexical`]): digits, signs, a point, an exponent, `INF`,
/// `NaN`, `true`, `false`.
fn in_number(gram: &[u8; 3]) -> bool {
    gram.iter()
        .all(|b| b.is_ascii_digit() || b"+-.eEINFNatrufls".contains(b))
}

/// Whether `text` has the 3-byte window `gram`. Without a branch in the loop,
/// so that it compiles to vector instructions.
#[inline]
fn has_trigram(text: &[u8], gram: [u8; 3]) -> bool {
    let Some(windows) = text.len().checked_sub(2) else {
        return false;
    };
    let (a, b, c) = (
        &text[..windows],
        &text[1..windows + 1],
        &text[2..windows + 2],
    );
    let mut found = false;
    for i in 0..windows {
        found |= (a[i] == gram[0]) & (b[i] == gram[1]) & (c[i] == gram[2]);
    }
    found
}

#[cfg(test)]
#[path = "substrings_tests.rs"]
mod tests;
