//! How a query uses the VS-tree: the policy, its switches and its counters.
//!
//! The engine intersects the VS-tree's signature candidates into the exact
//! per-variable candidate sets of a BGP (`candidates::generate`), and those
//! sets feed the cost-based planner — so *which* set a variable ends up with
//! decides the plan, and the plan decides the solution order. A policy may
//! therefore only change **how** a set is computed, never the set itself —
//! with one exception: `Auto` may *decline* to give a variable without a
//! set its first one (a *seed*, below), leaving it without a set as `Off`
//! does.
//!
//! * [`VsPolicy::Tree`] — the tree for every subject variable, as before
//!   this policy existed: an in-memory tree probes a small candidate set
//!   entry by entry (`VsTree::probe`), anything else walks the tree.
//! * [`VsPolicy::Auto`] (the default) — the same sets wherever it computes
//!   one, computed more cheaply where that is provably exact:
//!   - a variable whose candidate set already satisfies every bit the tree
//!     would test (all its edges with a known predicate also have a known
//!     neighbour, so the set was cut from exactly those edges) keeps its set
//!     minus non-entities, without touching the tree (*skipped*);
//!   - an out-of-core tree (`vstree.kv`, which cannot probe, and whose walk
//!     reads every page whose union holds the query) is not read at all: a
//!     candidate set to refine has the remaining predicate bits tested
//!     against the store (*store-checked*), and a variable without a set
//!     (all its edges' neighbours are variables, so its query signature is
//!     predicate bits only) gets the entities with those bits from the
//!     store's posting lists (*listed*). An entity's signature has the bit
//!     of predicate `p` in direction `d` iff the entity has an edge in `d`
//!     whose predicate encodes to that bit, which the store answers exactly
//!     (looking candidates up or merging posting lists, whichever its exact
//!     counts make cheaper). A store that knows when it changes keeps the
//!     sets listed for it, and lends them to the queries with the same bits
//!     ([`TripleSource::listed_entities`](crate::store::TripleSource::listed_entities));
//!     that is a *listed* seed as well: the same set, wherever it comes from;
//!   - a variable without a set is not seeded at all — by either kind of
//!     tree — where the seed cannot pay off:
//!     - *declined (single)*: the plan cannot read the variable's set: it
//!       occurs in one pattern only — or, when the plan search is the
//!       greedy one (more than 14 patterns, or more than 64 variables in the
//!       query), in one subject/object slot while another variable occupies
//!       two or more. (Only subject/object slots count: a mixed variable's
//!       predicate position binds another, hidden slot.) Never for a
//!       variable that a FILTER conjunct pushed into the BGP compares with
//!       constants by equality (`= c`, `sameTerm`, `IN (…)`): the plan is
//!       then chosen with that conjunct's estimate `k / NDV`, which reads
//!       the variable's distinct-value estimate — capped by a set — in
//!       whichever pattern it occurs. A seed would admit every value that
//!       pattern's scan gives the variable (each has the edge, so its
//!       signature has the bit), so the solutions **and the plan** are
//!       those of `Tree`: nothing changes but the work;
//!     - *declined (large)*: its seed could hold more than [`SEED_LIMIT`]
//!       entities — the least, over its query's predicate bits, of the
//!       store's distinct subjects (out-edges) or objects (in-edges) summed
//!       over the predicates behind the bit, an upper bound on the seed —
//!       and, on an out-of-core tree, the seed's listing cannot pay off. An
//!       out-of-core seed is a listing (above) whose price the store's exact
//!       counts give: the cheapest bit class's posting lists, then per
//!       further class the cheaper of its lists and the lookups of at most
//!       `min(that class's entries, bound)` members (the choice the listing
//!       itself makes). It is kept (*listed*, `Tree`'s set) when that price
//!       is at most the cheapest start any plan of the BGP has without it —
//!       a full scan of one pattern plus one lookup per scanned triple,
//!       `card × (1 + 64)`, least over the BGP's patterns: then the listing
//!       at most doubles that start, while it spares the scans a seed cuts
//!       (two large populations that barely overlap, `?x :p ?a . ?x :q ?b`,
//!       below). The same rule holds where only existence matters (the
//!       pattern of an `ASK` or `EXISTS`): a walk there stops at its first
//!       solution, but over two populations that barely overlap it may scan
//!       a whole one before it finds one (or finds there is none), which the
//!       listing spares; where a solution comes at once the listing (priced
//!       at most the cheapest start) costs more than the walk would. An
//!       in-memory tree's seed above the limit is always declined. The
//!       answers are those of `Tree`, but a seed feeds the planner's
//!       estimates for the variable (its distinct values become
//!       `min(statistic, seed size)`; the greedy planner also sizes and
//!       samples the set), so without it the plan — and with it the order
//!       of solutions without `ORDER BY` — can differ from `Tree`'s (and
//!       from `Auto`'s before this decision existed). That needs all of:
//!       the BGP is planned by the cost-based search (not a constant star,
//!       not a plan cached by an earlier structurally equal BGP of the
//!       query); the plan can read the variable's set (it is not of the
//!       *single* kind above); and the estimates the seed would have changed
//!       (the exact search reads only its size, which changes an estimate
//!       only when it is smaller than one of the variable's distinct-value
//!       statistics) lead the search to another plan. A `LIMIT` / `OFFSET`
//!       over an unspecified order may then select a different, equally
//!       valid slice. The decline saves the seed's cost and gives up its
//!       pruning, which costs time where that pruning was large — mainly
//!       two populations above the limit that barely overlap (`?x :p ?a .
//!       ?x :q ?b` where few subjects have both predicates): the seed would
//!       have cut the first scan to the overlap, without it the BGP scans
//!       one population in full (the same answers, more time). On an
//!       out-of-core tree that shape, with no other start, is listed as
//!       above (in an `ASK` or `EXISTS` too); an in-memory tree still pays
//!       it. Probing a deterministic sample of the cheapest bit's entities
//!       could tell that shape apart there too (not done);
//!   - everything else (an in-memory tree's probes and walks) as `Tree`.
//!
//!   Wherever both compute a set (every variable but the declined ones), on
//!   a tree consistent with the store the sets equal `Tree`'s, so with no
//!   large decline the plans, answers and their order are identical. After
//!   deletes the stored signatures are a superset (the tree is not shrunk):
//!   an in-memory tree gives the same sets as `Tree`; for an out-of-core
//!   tree the store's answer is exact against the current data and may keep
//!   fewer candidates than the stale entries would — the same answers, the
//!   order a freshly rebuilt tree would give (a reopened database drops a
//!   stale `vstree.kv` altogether).
//! * [`VsPolicy::Off`] — never consult the tree (as without one): the same
//!   answers, but plans — and so the order of solutions without `ORDER BY` —
//!   may differ.
//!
//! Under every policy, a BGP evaluated *restricted* (an OPTIONAL's right
//! side or a group's conjunct cut to the values the solutions before it
//! bind, see the engine's `sip` module) whose plan cannot depend on the
//! candidate sets — one pattern, a constant star, or a plan already cached —
//! is not refined at all (no decision is counted): the refinement only drops
//! values no solution has, so the same plan gives the same solutions in the
//! same order without it. So is the BGP right side of an OPTIONAL the
//! streaming executor runs (prepared once, for lookups per left solution),
//! also when it then runs it in full.
//!
//! The policy comes from, in order: the evaluator
//! ([`Evaluator::with_vs_policy`](super::Evaluator::with_vs_policy)), a
//! [`scoped_vs_policy`] override of the current thread, the process default
//! ([`set_default_vs_policy`]), and the environment variable
//! `GSTORE_VS_POLICY=auto|tree|off` (read once). Every decision depends only
//! on the query, the store's exact counts and the tree's kind — not on time,
//! nor on whether only the existence of the solutions matters — so it is
//! deterministic, and the same in both executors, which prepare a BGP the
//! same way; [`vs_stats`] counts them per thread.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

/// How a query uses the VS-tree (see the [module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VsPolicy {
    /// `Tree`'s sets wherever it computes one, computed without the tree
    /// where that is provably exact; the seeds that cannot pay off are
    /// declined (no set).
    #[default]
    Auto,
    /// The tree for every subject variable (the behaviour before `Auto`).
    Tree,
    /// Never the tree.
    Off,
}

impl VsPolicy {
    /// Parse `auto`, `tree` (also `on`) or `off` (ASCII case-insensitive).
    pub fn parse(s: &str) -> Option<VsPolicy> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "policy" => Some(VsPolicy::Auto),
            "tree" | "on" | "always" => Some(VsPolicy::Tree),
            "off" | "never" | "none" => Some(VsPolicy::Off),
            _ => None,
        }
    }

    /// The name [`parse`](Self::parse) reads back.
    pub fn as_str(self) -> &'static str {
        match self {
            VsPolicy::Auto => "auto",
            VsPolicy::Tree => "tree",
            VsPolicy::Off => "off",
        }
    }

    fn code(self) -> u8 {
        match self {
            VsPolicy::Auto => 0,
            VsPolicy::Tree => 1,
            VsPolicy::Off => 2,
        }
    }

    fn from_code(c: u8) -> Option<VsPolicy> {
        match c {
            0 => Some(VsPolicy::Auto),
            1 => Some(VsPolicy::Tree),
            2 => Some(VsPolicy::Off),
            _ => None,
        }
    }
}

/// The environment variable read (once) for the process default.
pub const VS_POLICY_ENV: &str = "GSTORE_VS_POLICY";

/// Process default; `UNSET` until set or read from the environment.
static DEFAULT: AtomicU8 = AtomicU8::new(UNSET);
const UNSET: u8 = u8::MAX;

thread_local! {
    static OVERRIDE: Cell<Option<VsPolicy>> = const { Cell::new(None) };
    static STATS: Cell<VsStats> = const { Cell::new(VsStats::ZERO) };
    static SEED_LIMIT_OVERRIDE: Cell<Option<u64>> = const { Cell::new(None) };
}

/// The most entities a seed may hold — by the store's upper bound — for
/// [`VsPolicy::Auto`] to compute it (see the [module docs](self): above it
/// the seed is *declined (large)*). 2¹⁶: computing a seed reads at least
/// the posting lists of its cheapest bit (or walks every tree node whose
/// union holds the query), while the BGP's own scans reach only the values
/// its plan joins — which, when a seed of that size could not shrink the
/// first scan much, is most often far fewer (an anchored start, a `LIMIT`).
pub const SEED_LIMIT: u64 = 1 << 16;

/// The seed limit in force on this thread: [`SEED_LIMIT`], unless a test
/// set another one with [`scoped_seed_limit`].
pub(crate) fn seed_limit() -> u64 {
    SEED_LIMIT_OVERRIDE.with(Cell::get).unwrap_or(SEED_LIMIT)
}

/// For tests: use `limit` instead of [`SEED_LIMIT`] for the queries
/// evaluated on this thread until the guard is dropped (`u64::MAX`: never
/// decline a seed as large; `0`: decline every seed whose bound is not 0).
/// The guard restores the previous limit and is `!Send`.
#[doc(hidden)]
pub fn scoped_seed_limit(limit: u64) -> SeedLimitGuard {
    let prev = SEED_LIMIT_OVERRIDE.with(|o| o.replace(Some(limit)));
    SeedLimitGuard {
        prev,
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous seed limit on drop (see [`scoped_seed_limit`]).
#[doc(hidden)]
#[must_use = "the limit applies until the guard is dropped"]
pub struct SeedLimitGuard {
    prev: Option<u64>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for SeedLimitGuard {
    fn drop(&mut self) {
        SEED_LIMIT_OVERRIDE.with(|o| o.set(self.prev));
    }
}

/// The built-in default: [`VsPolicy::Auto`] — for the binaries, the tests
/// and every user of the library. (Tests of the tree's own walk set
/// [`VsPolicy::Tree`] with [`scoped_vs_policy`].)
const BUILT_IN_DEFAULT: VsPolicy = VsPolicy::Auto;

/// The process default: [`set_default_vs_policy`]'s value, else
/// `GSTORE_VS_POLICY` (an unknown value is ignored), else [`VsPolicy::Auto`].
pub fn default_vs_policy() -> VsPolicy {
    if let Some(p) = VsPolicy::from_code(DEFAULT.load(Ordering::Relaxed)) {
        return p;
    }
    let p = std::env::var(VS_POLICY_ENV)
        .ok()
        .and_then(|v| VsPolicy::parse(&v))
        .unwrap_or(BUILT_IN_DEFAULT);
    // A concurrent `set_default_vs_policy` wins over the environment.
    let _ = DEFAULT.compare_exchange(UNSET, p.code(), Ordering::Relaxed, Ordering::Relaxed);
    VsPolicy::from_code(DEFAULT.load(Ordering::Relaxed)).unwrap_or(p)
}

/// Set the process default (over `GSTORE_VS_POLICY`).
pub fn set_default_vs_policy(policy: VsPolicy) {
    DEFAULT.store(policy.code(), Ordering::Relaxed);
}

/// The policy queries evaluated on this thread use unless their evaluator
/// sets one: the innermost [`scoped_vs_policy`], else the process default.
pub fn current_vs_policy() -> VsPolicy {
    OVERRIDE.with(Cell::get).unwrap_or_else(default_vs_policy)
}

/// Use `policy` for the queries evaluated on this thread until the guard is
/// dropped (then the previous override, if any, applies again). The guard is
/// `!Send`: it must be dropped on the thread that made it.
pub fn scoped_vs_policy(policy: VsPolicy) -> VsPolicyGuard {
    let prev = OVERRIDE.with(|o| o.replace(Some(policy)));
    VsPolicyGuard {
        prev,
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous thread override on drop (see [`scoped_vs_policy`]).
#[must_use = "the override ends when the guard is dropped"]
pub struct VsPolicyGuard {
    prev: Option<VsPolicy>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for VsPolicyGuard {
    fn drop(&mut self) {
        OVERRIDE.with(|o| o.set(self.prev));
    }
}

/// Per-thread counts of the VS-tree decisions, one per subject variable with
/// a non-empty query signature (see the [module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VsStats {
    /// Candidate set kept as it was (minus non-entities), tree not consulted.
    pub skipped: u64,
    /// Candidate set tested against the store (out-of-core tree).
    pub store_checked: u64,
    /// First set taken from the store's posting lists, or lent by the store
    /// that kept it since a query took it from them (out-of-core tree; above
    /// [`SEED_LIMIT`] only where the listing pays off, see the
    /// [module docs](self)).
    pub listed: u64,
    /// Candidate set probed entry by entry in an in-memory tree.
    pub probed: u64,
    /// Tree walked and intersected into an existing candidate set.
    pub walked: u64,
    /// Tree walked to give a variable without candidates its first set.
    pub seeded: u64,
    /// No first set given (by [`VsPolicy::Auto`]): the plan cannot read
    /// the variable's set (it occurs in one pattern only and no pushed
    /// FILTER equality estimates it; see the [module docs](self) for the
    /// greedy planner), so a set could change neither the plan nor the
    /// solutions.
    pub declined_single: u64,
    /// No first set given (by [`VsPolicy::Auto`]): the store's bound on the
    /// seed exceeds [`SEED_LIMIT`] — and on an out-of-core tree its listing
    /// costs more than the BGP's cheapest start.
    pub declined_large: u64,
    /// Tree present but not consulted because of [`VsPolicy::Off`].
    pub off: u64,
}

impl VsStats {
    const ZERO: VsStats = VsStats {
        skipped: 0,
        store_checked: 0,
        listed: 0,
        probed: 0,
        walked: 0,
        seeded: 0,
        declined_single: 0,
        declined_large: 0,
        off: 0,
    };

    /// Total decisions.
    pub fn total(&self) -> u64 {
        self.skipped
            + self.store_checked
            + self.listed
            + self.probed
            + self.walked
            + self.seeded
            + self.declined()
            + self.off
    }

    /// Seeds [`VsPolicy::Auto`] declined (neither tree nor store read).
    pub fn declined(&self) -> u64 {
        self.declined_single + self.declined_large
    }

    /// Decisions that read the tree (probes and walks).
    pub fn tree_reads(&self) -> u64 {
        self.probed + self.walked + self.seeded
    }
}

/// This thread's decision counts since it started or the last
/// [`reset_vs_stats`].
pub fn vs_stats() -> VsStats {
    STATS.with(Cell::get)
}

/// Zero this thread's decision counts.
pub fn reset_vs_stats() {
    STATS.with(|s| s.set(VsStats::ZERO));
}

/// One decision of the kind `f` selects.
pub(crate) fn count(f: impl FnOnce(&mut VsStats)) {
    STATS.with(|s| {
        let mut v = s.get();
        f(&mut v);
        s.set(v);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_round_trips() {
        for p in [VsPolicy::Auto, VsPolicy::Tree, VsPolicy::Off] {
            assert_eq!(VsPolicy::parse(p.as_str()), Some(p));
            assert_eq!(VsPolicy::from_code(p.code()), Some(p));
        }
        assert_eq!(VsPolicy::parse(" ON "), Some(VsPolicy::Tree));
        assert_eq!(VsPolicy::parse("bogus"), None);
    }

    #[test]
    fn scoped_override_nests_and_restores() {
        let base = current_vs_policy();
        {
            let _a = scoped_vs_policy(VsPolicy::Off);
            assert_eq!(current_vs_policy(), VsPolicy::Off);
            {
                let _b = scoped_vs_policy(VsPolicy::Tree);
                assert_eq!(current_vs_policy(), VsPolicy::Tree);
            }
            assert_eq!(current_vs_policy(), VsPolicy::Off);
        }
        assert_eq!(current_vs_policy(), base);
    }

    #[test]
    fn scoped_seed_limit_nests_and_restores() {
        assert_eq!(seed_limit(), SEED_LIMIT);
        {
            let _a = scoped_seed_limit(0);
            assert_eq!(seed_limit(), 0);
            {
                let _b = scoped_seed_limit(u64::MAX);
                assert_eq!(seed_limit(), u64::MAX);
            }
            assert_eq!(seed_limit(), 0);
            // Per thread.
            std::thread::spawn(|| assert_eq!(seed_limit(), SEED_LIMIT))
                .join()
                .unwrap();
        }
        assert_eq!(seed_limit(), SEED_LIMIT);
    }

    #[test]
    fn stats_count_per_thread() {
        reset_vs_stats();
        count(|s| s.skipped += 1);
        count(|s| s.seeded += 2);
        count(|s| s.declined_single += 1);
        count(|s| s.declined_large += 3);
        let s = vs_stats();
        assert_eq!(
            (s.skipped, s.seeded, s.declined(), s.total(), s.tree_reads()),
            (1, 2, 4, 7, 2)
        );
        std::thread::spawn(|| assert_eq!(vs_stats(), VsStats::default()))
            .join()
            .unwrap();
        reset_vs_stats();
        assert_eq!(vs_stats(), VsStats::default());
    }
}
