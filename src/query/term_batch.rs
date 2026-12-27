//! Tests of the terms of an out-of-core dictionary, a batch at a time.
//!
//! A text function in a FILTER ([`term_test`](super::term_test)) needs the
//! string of a term for each solution, and an out-of-core dictionary has it in a
//! cache at best: a lock, a hash table, a slot and the string, each somewhere
//! else in memory, for one solution after the other. The test itself takes a
//! small part of that time. Here the terms of a batch of solutions are asked for
//! together ([`Dictionary::visit_texts`]): the dictionary then waits for memory
//! once for many of them, and reads what is not in its cache in the order of its
//! pages. And of a text it has read before it may still know that the constant
//! is not in it ([`TextSieve`]), whatever constant was looked for then.
//!
//! What a pushed conjunct says of a solution depends on the values of its
//! variables only, and nothing else happens when it is evaluated
//! ([`Evaluator::expr_pushable`]), so it makes no difference in which order the
//! solutions are tested, nor whether one conjunct is tested on all of a batch
//! before the next is. The solutions that are left keep their order.
//!
//! Only conjuncts of one variable are tested so, and only in the materializing
//! executor and on lists of values. A streaming reader tests one solution at a
//! time — it may want no other — and asks the dictionary what it remembers for
//! each ([`Dictionary::term_passing`]). In memory a string is where the id says,
//! and nothing is gained.

use std::cell::Cell;

use super::filter_push::{Schedule, Verdicts, VERDICTS_MAX};
use super::term_test::TermTests;
use super::*;
use crate::dict::{Space, TextSieve};

/// Whether terms are tested in batches on this thread
/// ([`term_batches_on_this_thread`]). A test and benchmark hook, not an API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermBatches {
    /// Never, and each with its string (the behaviour before).
    Off,
    /// Where there are enough for a batch (the default).
    Auto,
}

thread_local! {
    /// See [`term_batches_on_this_thread`].
    static MODE: Cell<TermBatches> = const { Cell::new(TermBatches::Auto) };
}

/// Set the [`TermBatches`] mode of this thread until the returned guard is
/// dropped (the previous mode is then restored). A test hook: the differential
/// tests compare the modes.
#[doc(hidden)]
pub fn term_batches_on_this_thread(mode: TermBatches) -> TermBatchesGuard {
    TermBatchesGuard {
        previous: MODE.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`TermBatches`] mode of this thread when dropped
/// ([`term_batches_on_this_thread`]). The guard is `!Send`: dropped on another
/// thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct TermBatchesGuard {
    previous: TermBatches,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for TermBatchesGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = MODE.try_with(|m| m.set(previous));
    }
}

/// Fewer terms are tested one by one: a batch takes a few allocations.
const FEW: usize = 32;
/// How many terms are asked for together. (The query may be cancelled between
/// two batches, and the dictionary may hold a lock during one.)
const BATCH: usize = 1024;
/// Out of how many times as many texts as the dictionary keeps marks of a pass
/// notes them: of more, the next pass would find few of them left.
const MARKED: usize = 3;
/// The texts of a pass are noted if the dictionary does not remember more than one
/// in so many of those that are read.
const UNKNOWN: usize = 8;
/// After so many texts in a row that a constant may be in, for all that the
/// dictionary remembers of them, one after the other is read without asking: most
/// have it.
const ADMITTED: u32 = 64;

impl<S: TripleSource> Evaluator<'_, S> {
    /// Whether terms are tested in batches at all.
    pub(super) fn batches_terms(&self) -> bool {
        self.dict.is_disk_backed()
            && MODE.try_with(Cell::get).unwrap_or(TermBatches::Auto) != TermBatches::Off
    }

    /// The slot of the variable whose terms `tests` tests, if `n` of them are
    /// tested in batches.
    pub(super) fn batched_slot(&self, tests: &TermTests, n: usize) -> Option<usize> {
        tests.slot().filter(|_| n >= FEW && self.batches_terms())
    }

    /// The dictionary key of the term `id`, unless the dictionary remembers that
    /// `tests` do not hold for its text. (It is not asked any more once it has
    /// only known of texts that may pass, [`ADMITTED`] of them in a row.)
    pub(super) fn text_key(&self, id: u32, tests: &TermTests) -> Option<TermStr<'_>> {
        let sieve = tests.sieve().filter(|_| {
            let admitted = tests.admitted().get();
            admitted < ADMITTED && self.batches_terms()
        });
        match sieve {
            Some(sieve) => self.dict.term_passing(id, sieve, tests.admitted()),
            None => self.lookup_key(id, false),
        }
    }

    /// For which of `ids`, no more than a batch, `tests` of one variable hold.
    fn hold_for(&self, tests: &TermTests, ids: &[u32], holds: &mut Vec<bool>) {
        debug_assert!(ids.len() <= BATCH);
        holds.clear();
        holds.resize(ids.len(), false);
        let mut tested = 0;
        let sieve = tests.sieve();
        let spared = self.dict.visit_texts(ids, sieve, true, &mut |i, key| {
            tested += 1;
            holds[i] = tests.hold_for(key);
        });
        self.note_batch(tests, ids.len(), tested, spared);
    }

    /// `tests` were asked of `n` terms together: the strings of `tested` of them
    /// were tested, and of `spared` others the answer was known without.
    pub(super) fn note_batch(&self, tests: &TermTests, n: usize, tested: usize, spared: usize) {
        // (The strings of the rest were read, and what the dictionary then noted
        // of them was the answer.)
        tests.note_spared((n - tested) as u64);
        self.bump(|s| {
            s.batched_checks += n as u64;
            s.texts_spared += spared as u64;
        });
    }

    /// The members of `ids` that `tests` of one variable hold for, in their
    /// order; `None` once the query is cancelled.
    pub(super) fn terms_passing(&self, tests: &TermTests, ids: &[u32]) -> Option<Vec<u32>> {
        let (mut passing, mut holds) = (Vec::new(), Vec::new());
        for batch in ids.chunks(BATCH) {
            if self.cancelled() {
                return None;
            }
            self.hold_for(tests, batch, &mut holds);
            let held = batch.iter().zip(&holds).filter(|(_, &holds)| holds);
            passing.extend(held.map(|(&id, _)| id));
        }
        Some(passing)
    }

    /// Keep the rows of `rows[from..]` on which `tests`, the compiled form of
    /// conjunct `c` of `sched` over the variable of slot `v`, hold, in order;
    /// none of those not yet tested once the query is cancelled.
    pub(super) fn retain_tested(
        &self,
        rows: &mut Vec<Binding>,
        from: usize,
        sched: &Schedule<'_>,
        (c, v): (usize, usize),
        tests: &TermTests,
    ) {
        let (mut ids, mut holds) = (Vec::with_capacity(BATCH), Vec::new());
        let mut verdicts = sched.verdicts.borrow_mut();
        let verdicts = &mut verdicts[c];
        let (mut kept, mut at) = (from, from);
        while at < rows.len() && !self.cancelled() {
            let batch = at..rows.len().min(at + BATCH);
            let values = rows[batch.clone()].iter().filter_map(|b| b[v]);
            ids.clear();
            if let Verdicts::By(_, seen) = verdicts {
                // Each value once, as long as they are few.
                ids.extend(values.filter(|id| !seen.contains_key(id)));
                ids.sort_unstable();
                ids.dedup();
                self.hold_for(tests, &ids, &mut holds);
                seen.extend(ids.iter().copied().zip(holds.iter().copied()));
                for r in batch.clone() {
                    if rows[r][v].is_some_and(|id| seen.get(&id) == Some(&true)) {
                        rows.swap(kept, r);
                        kept += 1;
                    }
                }
                if seen.len() > VERDICTS_MAX {
                    *verdicts = Verdicts::Off;
                }
            } else {
                ids.extend(values);
                self.hold_for(tests, &ids, &mut holds);
                let mut holds = holds.iter();
                for r in batch.clone() {
                    if rows[r][v].is_some() && holds.next() == Some(&true) {
                        rows.swap(kept, r);
                        kept += 1;
                    }
                }
            }
            at = batch.end;
        }
        rows.truncate(kept);
    }

    /// What the texts of a pass over the terms `ids`, ascending, that `tests`
    /// tests must hold, if the dictionary is to be asked what it remembers of them
    /// and to note what it does not: not for the first such pass, which may be the
    /// only one, nor where others take the marks
    /// ([`TextMarks::notes_pass`](crate::dict::TextMarks)).
    pub(super) fn pass_sieve(&self, tests: &[TermTests], ids: &[u32]) -> Option<TextSieve> {
        if !self.batches_terms() {
            return None;
        }
        let sieve = tests.iter().filter_map(TermTests::sieve).cloned();
        let sieve = sieve.reduce(|all, sieve| all.and(&sieve))?;
        let marks = self.dict.text_marks()?;
        let kept = ids.len() <= marks.len().saturating_mul(MARKED);
        (kept && marks.notes_pass(ids)).then_some(sieve)
    }

    /// The members of `ids` but those of whose texts the dictionary remembers that
    /// `sieve`, that of `tests`, is not for them, and whether it is to be asked
    /// again when they are read: only if there is something to note, that is, it
    /// does not remember a good part of these. (Else it has said all it knows, and
    /// where most texts hold a constant they are read as if there were no marks.)
    /// `None` once the query is cancelled.
    pub(super) fn not_spared(
        &self,
        mut ids: Vec<u32>,
        sieve: &TextSieve,
        tests: &[TermTests],
    ) -> Option<(Vec<u32>, bool)> {
        let Some(marks) = self.dict.text_marks() else {
            return Some((ids, false));
        };
        let all = ids.len();
        let (mut seen, mut unknown, mut stopped) = (0usize, 0usize, false);
        ids.retain(|&id| {
            seen += 1;
            stopped = stopped || (seen.is_multiple_of(BATCH) && self.cancelled());
            let mark = marks.get(Space::of_id(id), id);
            unknown += usize::from(mark.is_none());
            !stopped && mark.is_none_or(|mark| sieve.admits(mark))
        });
        if stopped {
            return None;
        }
        let spared = all - ids.len();
        if let Some(first) = tests.first() {
            self.note_batch(first, spared, 0, spared);
        }
        let to_note = unknown * UNKNOWN > ids.len();
        Some((ids, to_note))
    }
}
