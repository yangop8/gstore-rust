//! Aggregates answered from the store's indexes and statistics, without
//! producing the WHERE solutions.
//!
//! A child module of the evaluator, like `aggregate` (which counts, groups
//! and sorts solutions that were produced). It never changes an answer: a
//! query it does not take falls through to the evaluation it replaces, and
//! one it takes returns the same rows in the same order. Its rules run only
//! with [`TopKOptions::early_termination`] on.
//!
//! # Counts of one triple pattern
//!
//! A query whose only results are counts (`count_items` in `aggregate`) and
//! whose WHERE clause is one triple pattern with distinct variables has one
//! solution per triple the pattern matches, so its counts are statistics of
//! the store, exact by the contract of [`TripleSource`] ("Statistics are
//! exact"):
//!
//! | pattern | `COUNT(*)`, `COUNT(?v)` | `COUNT(DISTINCT ?v)` |
//! |---|---|---|
//! | `?s ?p ?o` | `triple_count` | `distinct_subjects`, `num_predicates`, `distinct_objects` |
//! | `?s <p> ?o` | `count_so_by_p` | `pred_distinct_subj`, `pred_distinct_obj` |
//! | `<s> <p> ?o` | `count_o_by_sp` | the same |
//! | `?s <p> <o>` | `count_s_by_po` | the same |
//!
//! A variable the pattern does not bind counts 0, and so does everything
//! when a constant of the pattern is not in the dictionary. The counts of a
//! query come all from the store or all from its streamed solutions: when one
//! has no entry in the table, reading the others would save nothing.
//!
//! What is not read from the store:
//!
//! * a mixed variable (in predicate position here and bound some other way
//!   elsewhere) and a variable the pattern repeats: such a pattern does not
//!   have one solution per triple;
//! * the counts of a predicate whose count is not below 2³¹
//!   (`EXACT_COUNT_LIMIT`): the on-disk store keeps it in 32 bits that
//!   saturate at `u32::MAX`, and a transaction adjusts a saturated count;
//! * a distinct count that a transaction's changes make the store look up
//!   more than [`STAT_PROBE_LIMIT`] keys for
//!   ([`TripleSource::distinct_stat_probes`]): the lookups cannot be
//!   cancelled, the streamed count can.
//!
//! # `OPTIONAL`s that change no count
//!
//! `L OPTIONAL { ?c <p> ?o }` has exactly the solutions of `L`, one for one,
//! when `<p>` has at most one triple per subject — `count_so_by_p` equals
//! `pred_distinct_subj` — and `L` always binds `?c`: a solution of `L` either
//! gains its one `?o` or stays as it is. When only counts are asked for, and
//! none of `?o`, the `OPTIONAL` is not evaluated. The mirrored form
//! `OPTIONAL { ?s <p> ?c }` needs at most one triple per object. An
//! `OPTIONAL` of one pattern all of whose variables `L` always binds
//! (`OPTIONAL { ?c <p> "x" }`, `OPTIONAL { ?a <p> ?b }`) matches once or not
//! at all whatever the statistics say, and so does one of the first two
//! forms whose predicate is not in the dictionary.
//!
//! The rule takes the `OPTIONAL`s off the end of the WHERE clause one at a
//! time until one does not qualify; what is left is counted from the store
//! when it is one triple pattern, else streamed. Conditions on the query are
//! checked before any statistic is read. An `OPTIONAL` with a `FILTER` stays,
//! and so does one that binds a variable that occurs anywhere else.

use super::aggregate::CountItem;
use super::*;
use crate::store::{DistinctStat, EXACT_COUNT_LIMIT};

/// The most keys a distinct-value statistic may look up for a transaction's
/// changes to be used ([`TripleSource::distinct_stat_probes`]): nothing polls
/// the cancel flag between the lookups.
pub(super) const STAT_PROBE_LIMIT: u64 = 4096;

/// How a count is read from the store.
#[derive(Clone, Copy)]
enum StoredCount {
    /// 0: the pattern does not bind the variable.
    Zero,
    /// The number of triples the pattern matches.
    Triples,
    /// A distinct-value statistic.
    Distinct(DistinctStat),
}

/// An end of an `OPTIONAL`'s triple pattern, for one solution of its left
/// side.
enum End<'t> {
    Constant,
    /// A variable the left side always binds.
    Given,
    /// Any other variable.
    Free(&'t str),
}

impl<'t> End<'t> {
    /// `None` for a mixed variable.
    fn of(t: &'t PatternTerm, left: &GraphPattern, layout: &VarLayout) -> Option<End<'t>> {
        let Some(v) = t.as_var() else {
            return Some(End::Constant);
        };
        if layout.pred_alias.contains_key(layout.index.get(v)?) {
            return None;
        }
        Some(if always_binds(left, v) {
            End::Given
        } else {
            End::Free(v)
        })
    }
}

/// Whether every solution of `gp` binds `v`. Conservative: `false` for what
/// it does not look into (a sub-`SELECT`, a `SERVICE`).
fn always_binds(gp: &GraphPattern, v: &str) -> bool {
    let is = |t: &PatternTerm| t.as_var() == Some(v);
    match gp {
        GraphPattern::Empty | GraphPattern::SubSelect(_) | GraphPattern::Service { .. } => false,
        GraphPattern::Bgp(tps) => tps
            .iter()
            .any(|tp| is(&tp.subject) || is(&tp.predicate) || is(&tp.object)),
        GraphPattern::Path(p) => is(&p.subject) || is(&p.object),
        GraphPattern::Join(a, b) => always_binds(a, v) || always_binds(b, v),
        GraphPattern::Union(a, b) => always_binds(a, v) && always_binds(b, v),
        // An OPTIONAL's or a MINUS's right side binds nothing for sure, and a
        // BIND whose expression fails leaves its variable unbound.
        GraphPattern::LeftJoin(a, _, _)
        | GraphPattern::Minus(a, _)
        | GraphPattern::Filter(_, a)
        | GraphPattern::Extend(a, _, _)
        | GraphPattern::Graph(_, a) => always_binds(a, v),
        GraphPattern::Values(vars, rows) => vars
            .iter()
            .position(|x| x == v)
            .is_some_and(|i| rows.iter().all(|r| matches!(r.get(i), Some(Some(_))))),
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// `gp` compiled when it is one triple pattern with exactly one solution
    /// per triple it matches: its variables are distinct and none is mixed.
    /// `None` otherwise; `Some(None)` when a constant is not in the
    /// dictionary (no triple matches).
    fn lone_pattern(&self, gp: &GraphPattern, layout: &VarLayout) -> Option<Option<PatPlan>> {
        let GraphPattern::Bgp(tps) = gp else {
            return None;
        };
        let [tp] = tps.as_slice() else {
            return None;
        };
        let mut seen = Vec::with_capacity(3);
        for v in [&tp.subject, &tp.predicate, &tp.object]
            .into_iter()
            .filter_map(PatternTerm::as_var)
        {
            let col = *layout.index.get(v)?;
            if seen.contains(&col) || layout.pred_alias.contains_key(&col) {
                return None;
            }
            seen.push(col);
        }
        Some(self.compile_pattern(tp, layout))
    }

    /// Whether the store answers the distinct-value statistics `stats` with
    /// few enough lookups ([`STAT_PROBE_LIMIT`]).
    fn stats_are_cheap(&self, stats: &[DistinctStat]) -> bool {
        let probes = stats
            .iter()
            .map(|&s| self.store.distinct_stat_probes(s))
            .fold(0, u64::saturating_add);
        probes <= STAT_PROBE_LIMIT
    }

    fn distinct_stat(&self, stat: DistinctStat) -> u64 {
        (match stat {
            DistinctStat::Subjects => self.store.distinct_subjects(),
            DistinctStat::Objects => self.store.distinct_objects(),
            DistinctStat::Predicates => self.store.num_predicates(),
            DistinctStat::SubjectsOf(p) => self.store.pred_distinct_subj(p),
            DistinctStat::ObjectsOf(p) => self.store.pred_distinct_obj(p),
        }) as u64
    }

    /// Every count of `items` over the solutions of `pattern`, from the
    /// store (see the module docs); `None` when one of them has to be
    /// counted from the solutions.
    pub(super) fn store_counts(
        &self,
        items: &[CountItem],
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Option<Vec<u64>> {
        let Some(plan) = self.lone_pattern(pattern, layout)? else {
            self.bump(|s| s.index_counts += 1);
            return Some(vec![0; items.len()]);
        };
        // The variables with the statistic their distinct values have.
        type Column = (usize, StoredCount);
        let columns: Vec<Column> = match (plan.s, plan.p, plan.o) {
            (Slot::Var(s), Slot::Var(p), Slot::Var(o)) => vec![
                (s, StoredCount::Distinct(DistinctStat::Subjects)),
                (p, StoredCount::Distinct(DistinctStat::Predicates)),
                (o, StoredCount::Distinct(DistinctStat::Objects)),
            ],
            (Slot::Var(s), Slot::Const(p), Slot::Var(o)) => vec![
                (s, StoredCount::Distinct(DistinctStat::SubjectsOf(p))),
                (o, StoredCount::Distinct(DistinctStat::ObjectsOf(p))),
            ],
            (Slot::Const(_), Slot::Const(_), Slot::Var(v))
            | (Slot::Var(v), Slot::Const(_), Slot::Const(_)) => vec![(v, StoredCount::Triples)],
            _ => return None,
        };
        let counts: Vec<StoredCount> = items
            .iter()
            .map(|item| match *item {
                CountItem::Star => Some(StoredCount::Triples),
                CountItem::Var { col: None, .. } => Some(StoredCount::Zero),
                CountItem::Var {
                    col: Some(col),
                    distinct,
                } => {
                    let &(_, stat) = columns.iter().find(|&&(c, _)| c == col)?;
                    Some(if distinct { stat } else { StoredCount::Triples })
                }
            })
            .collect::<Option<_>>()?;
        // The number of triples; `None` for a predicate whose statistics may
        // not be exact.
        let triples = match (plan.s, plan.p, plan.o) {
            (Slot::Const(s), Slot::Const(p), _) => self.store.count_o_by_sp(s, p),
            (_, Slot::Const(p), Slot::Const(o)) => self.store.count_s_by_po(p, o),
            (_, Slot::Const(p), _) => {
                let n = self.store.count_so_by_p(p);
                if n >= EXACT_COUNT_LIMIT {
                    return None;
                }
                n
            }
            _ => self.store.triple_count(),
        };
        let mut stats: Vec<DistinctStat> = Vec::new();
        for c in &counts {
            if let StoredCount::Distinct(stat) = *c {
                if !stats.contains(&stat) {
                    stats.push(stat);
                }
            }
        }
        if !self.stats_are_cheap(&stats) {
            return None;
        }
        self.bump(|s| s.index_counts += 1);
        Some(
            counts
                .into_iter()
                .map(|c| match c {
                    StoredCount::Zero => 0,
                    StoredCount::Triples => triples,
                    StoredCount::Distinct(stat) => self.distinct_stat(stat),
                })
                .collect(),
        )
    }

    /// `pattern` without the `OPTIONAL`s at its end that change neither how
    /// many solutions there are nor what `items` count (see the module docs).
    pub(super) fn without_idle_optionals<'p>(
        &self,
        items: &[CountItem],
        mut pattern: &'p GraphPattern,
        layout: &VarLayout,
    ) -> &'p GraphPattern {
        while let GraphPattern::LeftJoin(left, right, filters) = pattern {
            if !filters.is_empty() || !self.optional_changes_no_count(items, left, right, layout) {
                break;
            }
            self.bump(|s| s.skipped_optionals += 1);
            pattern = left;
        }
        pattern
    }

    /// Whether `left OPTIONAL { right }` has one solution per solution of
    /// `left` and binds nothing `items` count that `left` does not.
    fn optional_changes_no_count(
        &self,
        items: &[CountItem],
        left: &GraphPattern,
        right: &GraphPattern,
        layout: &VarLayout,
    ) -> bool {
        let GraphPattern::Bgp(tps) = right else {
            return false;
        };
        let [tp] = tps.as_slice() else {
            return false;
        };
        if tp.predicate.as_var().is_some() {
            return false;
        }
        let end = |t| End::of(t, left, layout);
        let (Some(s), Some(o)) = (end(&tp.subject), end(&tp.object)) else {
            return false;
        };
        let (free, subject_given) = match (s, o) {
            // At most the one triple `left`'s solution spells out.
            (End::Constant | End::Given, End::Constant | End::Given) => return true,
            (End::Given, End::Free(v)) => (v, true),
            (End::Free(v), End::Given) => (v, false),
            _ => return false,
        };
        // The new variable is the OPTIONAL's alone. (The rest of such a query
        // names no variable, and the OPTIONALs after this one, taken off
        // already, did not name it: they would not have qualified.)
        let mut left_vars = Vec::new();
        left.collect_vars(&mut left_vars);
        let counted = items.iter().any(
            |item| matches!(item, CountItem::Var { col: Some(c), .. } if layout.names[*c] == free),
        );
        if counted || left_vars.iter().any(|v| v == free) {
            return false;
        }
        let Some(p) = self.pred_id_of(&tp.predicate) else {
            return true;
        };
        let stat = if subject_given {
            DistinctStat::SubjectsOf(p)
        } else {
            DistinctStat::ObjectsOf(p)
        };
        let n = self.store.count_so_by_p(p);
        n < EXACT_COUNT_LIMIT && self.stats_are_cheap(&[stat]) && self.distinct_stat(stat) == n
    }
}
