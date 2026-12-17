//! The hash index both executors probe for OPTIONAL, MINUS and the joins
//! whose shared variables some solutions leave unbound (review
//! sparqlconf#2 / query#10).
//!
//! SPARQL's compatible-merge treats an unbound variable as a wildcard: a
//! solution that leaves a shared variable unbound is compatible with every
//! value of it. A plain hash table keyed on the shared variables cannot
//! answer that, which is why OPTIONAL and MINUS used to compare every left
//! solution with every right one, and why a join fell back to the full
//! cross product as soon as one row left a shared variable unbound —
//! quadratic work on results the streaming executor produced in linear time.
//!
//! [`RowIndex`] splits the right operand by *which* shared variables each
//! row binds (in practice one or two groups: an OPTIONAL's matched and
//! unmatched rows) and hashes every group on exactly those. A left solution
//! then looks each group up on the shared variables both sides bind — the
//! group's whole key when it binds all of them, a lazily built index on the
//! part it binds otherwise — and a group it shares no bound variable with
//! matches it whole. The candidates are exactly the rows that agree with the
//! left solution on every shared variable both bind, in the right operand's
//! order, so the operators keep their output order (left-major,
//! right-minor) and the work is the size of the output, not the product.
//!
//! A group's whole-key index holds no heap block per key (K.9): the key's
//! values sit inline in the table (up to [`INLINE_KEY_VARS`] variables)
//! and its rows are a chain through one `next` array of the index, as in
//! the hash join's table. A block per key (its values, its rows) cost two
//! small allocations per distinct key; once freed, hundreds of thousands
//! of them stayed in glibc's fastbins, and the thread's next larger
//! allocation merged them all at once (one call of about 100 ms).
//!
//! The partial indexes are bounded (round-3 review): together they hold at
//! most [`PARTIAL_INDEX_FACTOR`] times the operand's rows. Left solutions
//! binding many different parts of a group's key (each a VALUES row
//! binding another subset, say) used to build and keep one full index of
//! the group per part — memory growing as |right| × parts, 1.6 GB for
//! 1,000 parts over 10,000 rows; once the bound is reached, a part without
//! an index is answered by a scan of its group, as the nested loop did.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::ControlFlow;

use super::{Binding, FxBuildHasher};

/// The partial indexes of a [`RowIndex`] hold at most this many times its
/// rows together; a part without an index past that is scanned.
pub(super) const PARTIAL_INDEX_FACTOR: usize = 4;

thread_local! {
    /// The rows the dropped [`RowIndex`]es of this thread looked at (see
    /// [`rows_visited_on_this_thread`]).
    static VISITED: Cell<u64> = const { Cell::new(0) };
}

/// How many rows the [`RowIndex`]es of this thread looked at, counted when
/// each is dropped: one per candidate handed out, plus the rows a partial
/// lookup scanned or indexed. The evaluator reports the part its
/// evaluation added as `EvalStats::join_probe_rows`, a work counter that
/// stays about the operators' output where a nested loop would count
/// |left| × |right| (round-3 review: the scaling tests of these operators
/// timed them, and failed on a busy machine).
pub(super) fn rows_visited_on_this_thread() -> u64 {
    VISITED.try_with(Cell::get).unwrap_or(0)
}

/// Row indices of the right operand, ascending.
type Rows = Vec<usize>;
/// Key values (one per key variable, in key order) → the rows holding them
/// (a partial index).
type KeyIndex = HashMap<Vec<u32>, Rows, FxBuildHasher>;

/// The end of a chain in [`RowIndex::next`].
const END: usize = usize::MAX;

/// The most key variables a group's whole-key index holds inline; a longer
/// key is a boxed slice (one block per key, for its values; its rows are
/// chained like an inline key's).
const INLINE_KEY_VARS: usize = 4;

/// The rows holding one key: the first and the last of its chain (the
/// rows in between follow [`RowIndex::next`]).
#[derive(Clone, Copy)]
struct Chain {
    first: usize,
    last: usize,
}

/// A group's whole-key index: its key values (one per key variable, in
/// key order) → their rows' [`Chain`]. Every key of a group has the
/// group's key length, so an inline key is padded with 0 unambiguously.
enum FullIndex {
    /// Keys of at most [`INLINE_KEY_VARS`] variables.
    Inline(HashMap<[u32; INLINE_KEY_VARS], Chain, FxBuildHasher>),
    /// Longer keys (looked up by a slice).
    Wide(HashMap<Box<[u32]>, Chain, FxBuildHasher>),
}

/// The value of `v` in `row` as a key part (`u32::MAX` if unbound, as
/// before; a whole-key index holds rows that bind the whole key and is
/// probed only by left solutions that do).
fn key_part(row: &Binding, v: usize) -> u32 {
    row[v].unwrap_or(u32::MAX)
}

/// `row`'s values of `key` (at most [`INLINE_KEY_VARS`]), padded with 0.
fn inline_key(key: &[usize], row: &Binding) -> [u32; INLINE_KEY_VARS] {
    let mut k = [0; INLINE_KEY_VARS];
    for (slot, &v) in k.iter_mut().zip(key) {
        *slot = key_part(row, v);
    }
    k
}

impl FullIndex {
    /// An empty index for keys of `vars` variables.
    fn new(vars: usize) -> FullIndex {
        if vars <= INLINE_KEY_VARS {
            FullIndex::Inline(HashMap::default())
        } else {
            FullIndex::Wide(HashMap::default())
        }
    }

    /// Append row `ri` (`row`) to its key's chain: rows are appended in
    /// ascending order, so every chain is. `scratch` holds a wide key.
    fn append(
        &mut self,
        key: &[usize],
        row: &Binding,
        ri: usize,
        next: &mut [usize],
        scratch: &mut Vec<u32>,
    ) {
        let new = Chain {
            first: ri,
            last: ri,
        };
        let chain = match self {
            FullIndex::Inline(map) => map.entry(inline_key(key, row)).or_insert(new),
            FullIndex::Wide(map) => {
                scratch.clear();
                scratch.extend(key.iter().map(|&v| key_part(row, v)));
                match map.get_mut(scratch.as_slice()) {
                    Some(chain) => chain,
                    None => map.entry(scratch.as_slice().into()).or_insert(new),
                }
            }
        };
        if chain.last != ri {
            next[chain.last] = ri;
            chain.last = ri;
        }
    }

    /// The first row of the chain of `l`'s values of `key` ([`END`] when
    /// no row holds them). A wide key is collected first (one short-lived
    /// block per probe, as every probe had before).
    fn first(&self, key: &[usize], l: &Binding) -> usize {
        let chain = match self {
            FullIndex::Inline(map) => map.get(&inline_key(key, l)),
            FullIndex::Wide(map) => {
                let k: Vec<u32> = key.iter().map(|&v| key_part(l, v)).collect();
                map.get(k.as_slice())
            }
        };
        chain.map_or(END, |c| c.first)
    }
}

/// The rows of a solution set that bind the same shared variables.
struct Group {
    /// The shared variables every row of the group binds (and no other
    /// shared variable), in the order the shared variables were given.
    key: Vec<usize>,
    /// The group's rows, ascending.
    rows: Rows,
    /// The rows by their values of `key` (empty when `key` is), chained
    /// through [`RowIndex::next`].
    full: FullIndex,
    /// Indexes on a strict, non-empty part of `key`, built the first time a
    /// left solution binds just that part. Keyed by the part.
    partial: RefCell<HashMap<Vec<usize>, KeyIndex>>,
}

impl Group {
    /// The group's rows that hold `values` in the variables `part`, which
    /// is a strict, non-empty part of the key (a copy: the index may be
    /// built here, and the caller's sink may probe again). An index on
    /// `part` is built only while `held` (the entries every partial index
    /// of the [`RowIndex`] holds) stays within `cap`; past it the group is
    /// scanned.
    fn partial_lookup(
        &self,
        all: &[Binding],
        part: &[usize],
        values: &[u32],
        held: &Cell<usize>,
        cap: usize,
        visited: &Cell<u64>,
    ) -> Rows {
        if let Some(found) = self.partial.borrow().get(part) {
            return found.get(values).cloned().unwrap_or_default();
        }
        // Scanned or indexed: every row of the group is looked at.
        visited.set(visited.get() + self.rows.len() as u64);
        let entries = held.get().saturating_add(self.rows.len());
        if entries > cap {
            return self
                .rows
                .iter()
                .copied()
                .filter(|&ri| {
                    part.iter()
                        .zip(values)
                        .all(|(&v, &x)| all[ri][v].unwrap_or(u32::MAX) == x)
                })
                .collect();
        }
        held.set(entries);
        let mut index = KeyIndex::default();
        for &ri in &self.rows {
            let k = part
                .iter()
                .map(|&v| all[ri][v].unwrap_or(u32::MAX))
                .collect();
            index.entry(k).or_default().push(ri);
        }
        let found = index.get(values).cloned().unwrap_or_default();
        self.partial.borrow_mut().insert(part.to_vec(), index);
        found
    }
}

/// A solution set (the right operand of a join, OPTIONAL or MINUS) indexed
/// on the shared variables, for finding the rows that agree with a left
/// solution on every shared variable both bind. Built over the rows it is
/// given; every lookup takes the same slice again.
pub(super) struct RowIndex {
    /// The rows grouped by the shared variables they bind, in the order of
    /// each group's first row.
    groups: Vec<Group>,
    /// Per row of the operand: the next row of its key's chain in its
    /// group's whole-key index ([`END`] at a chain's end, and for the rows
    /// of a group without a key). Empty when no group has a key (nothing
    /// is chained: no shared variable, or no row binding one).
    next: Vec<usize>,
    /// The entries (row references) every group's partial indexes hold
    /// together, and the most they may ([`PARTIAL_INDEX_FACTOR`] × rows).
    partial_held: Cell<usize>,
    partial_cap: usize,
    /// The rows looked at so far (see [`rows_visited_on_this_thread`]).
    visited: Cell<u64>,
}

impl Drop for RowIndex {
    fn drop(&mut self) {
        let n = self.visited.get();
        if n > 0 {
            let _ = VISITED.try_with(|v| v.set(v.get().wrapping_add(n)));
        }
    }
}

impl RowIndex {
    /// Index `rows` on `shared`, the variables the two operands share
    /// (which variables are listed only affects speed: the operators still
    /// check full compatibility on what a lookup returns).
    pub(super) fn new(rows: &[Binding], shared: &[usize]) -> RowIndex {
        let mut vars: Vec<usize> = Vec::with_capacity(shared.len());
        for &v in shared {
            if !vars.contains(&v) {
                vars.push(v);
            }
        }
        let mut groups: Vec<Group> = Vec::new();
        // The group of each binding pattern seen so far.
        let mut by_key: HashMap<Vec<usize>, usize, FxBuildHasher> = HashMap::default();
        let mut key: Vec<usize> = Vec::with_capacity(vars.len());
        // Allocated with the first keyed row: a solution set without one
        // (an OPTIONAL no left solution shares a variable with, a join of
        // disconnected parts) is one key-less group that chains nothing.
        let mut next: Vec<usize> = Vec::new();
        let mut scratch: Vec<u32> = Vec::new();
        for (ri, r) in rows.iter().enumerate() {
            key.clear();
            key.extend(vars.iter().copied().filter(|&v| r[v].is_some()));
            let gi = match by_key.get(key.as_slice()) {
                Some(&gi) => gi,
                None => {
                    by_key.insert(key.clone(), groups.len());
                    groups.push(Group {
                        key: key.clone(),
                        rows: Vec::new(),
                        full: FullIndex::new(key.len()),
                        partial: RefCell::default(),
                    });
                    groups.len() - 1
                }
            };
            let g = &mut groups[gi];
            g.rows.push(ri);
            if !g.key.is_empty() {
                if next.is_empty() {
                    next = vec![END; rows.len()];
                }
                g.full.append(&g.key, r, ri, &mut next, &mut scratch);
            }
        }
        RowIndex {
            groups,
            next,
            partial_held: Cell::new(0),
            partial_cap: PARTIAL_INDEX_FACTOR.saturating_mul(rows.len()),
            visited: Cell::new(0),
        }
    }

    /// The entries the partial indexes hold (a work counter for tests).
    #[cfg(test)]
    pub(super) fn partial_entries(&self) -> usize {
        self.partial_held.get()
    }

    /// Feed `f` the index of every row of `rows` (the slice the index was
    /// built over) that agrees with `l` on each shared variable both bind,
    /// ascending, until `f` breaks.
    pub(super) fn for_each_candidate<B>(
        &self,
        rows: &[Binding],
        l: &Binding,
        mut f: impl FnMut(usize) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match self.groups.as_slice() {
            [] => ControlFlow::Continue(()),
            [g] => self.group_candidates(g, rows, l, &mut f),
            _ => {
                // Several groups: collect, then visit in the operand's order.
                let mut all: Rows = Vec::new();
                for g in &self.groups {
                    let _ = self.group_candidates(g, rows, l, &mut |ri| {
                        all.push(ri);
                        ControlFlow::<()>::Continue(())
                    });
                }
                all.sort_unstable();
                for ri in all {
                    f(ri)?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    /// The candidates of one group, ascending (see [`for_each_candidate`](Self::for_each_candidate)).
    fn group_candidates<B>(
        &self,
        g: &Group,
        rows: &[Binding],
        l: &Binding,
        f: &mut impl FnMut(usize) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let bound = g.key.iter().filter(|&&v| l[v].is_some()).count();
        let mut f = |ri: usize| {
            self.visited.set(self.visited.get() + 1);
            f(ri)
        };
        if bound == 0 {
            // No shared variable bound on both sides: every row agrees.
            for &ri in &g.rows {
                f(ri)?;
            }
        } else if bound == g.key.len() {
            let mut ri = g.full.first(&g.key, l);
            while ri != END {
                f(ri)?;
                ri = self.next[ri];
            }
        } else {
            let part: Vec<usize> = g.key.iter().copied().filter(|&v| l[v].is_some()).collect();
            let values: Vec<u32> = part.iter().map(|&v| l[v].unwrap_or(u32::MAX)).collect();
            for ri in g.partial_lookup(
                rows,
                &part,
                &values,
                &self.partial_held,
                self.partial_cap,
                &self.visited,
            ) {
                f(ri)?;
            }
        }
        ControlFlow::Continue(())
    }

    /// MINUS: whether some row agrees with `l` on every shared variable both
    /// bind *and* both bind at least one shared variable (SPARQL 1.1 §18.5
    /// Minus: compatible, with intersecting domains). A group that binds no
    /// variable `l` binds can never remove it, so it is not even looked at.
    pub(super) fn removes(&self, rows: &[Binding], l: &Binding) -> bool {
        self.groups.iter().any(|g| {
            g.key.iter().any(|&v| l[v].is_some())
                && self
                    .group_candidates(g, rows, l, &mut |_| ControlFlow::Break(()))
                    .is_break()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SplitMix64.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Random rows over `width` variables binding (some of) `vars`.
    fn rows(rng: &mut Rng, width: usize, vars: &[usize], n: usize) -> Vec<Binding> {
        (0..n)
            .map(|_| {
                let mut b = Binding::unbound(width);
                for &v in vars {
                    if rng.below(4) != 0 {
                        b[v] = Some(rng.below(3) as u32);
                    }
                }
                b
            })
            .collect()
    }

    /// The rows agreeing with `l` on every shared variable both bind, by a
    /// scan (the definition).
    fn agreeing(right: &[Binding], shared: &[usize], l: &Binding) -> Vec<usize> {
        (0..right.len())
            .filter(|&ri| {
                shared.iter().all(|&v| match (l[v], right[ri][v]) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                })
            })
            .collect()
    }

    #[test]
    fn candidates_are_the_agreeing_rows_in_order() {
        let mut rng = Rng(17);
        let width = 6;
        for _ in 0..3000 {
            let lvars: Vec<usize> = (0..width).filter(|_| rng.below(2) == 0).collect();
            let rvars: Vec<usize> = (0..width).filter(|_| rng.below(2) == 0).collect();
            let (nl, nr) = (rng.below(10), rng.below(12));
            let left = rows(&mut rng, width, &lvars, nl);
            let right = rows(&mut rng, width, &rvars, nr);
            let shared: Vec<usize> = lvars
                .iter()
                .copied()
                .filter(|v| rvars.contains(v))
                .collect();
            let index = RowIndex::new(&right, &shared);
            for l in &left {
                let mut got = Vec::new();
                let _ = index.for_each_candidate(&right, l, |ri| {
                    got.push(ri);
                    ControlFlow::<()>::Continue(())
                });
                assert_eq!(got, agreeing(&right, &shared, l), "{l:?} {right:?}");
                // A second probe of the same part reuses its index.
                let mut again = Vec::new();
                let _ = index.for_each_candidate(&right, l, |ri| {
                    again.push(ri);
                    ControlFlow::<()>::Continue(())
                });
                assert_eq!(again, got);
                let removes = agreeing(&right, &shared, l).into_iter().any(|ri| {
                    shared
                        .iter()
                        .any(|&v| l[v].is_some() && right[ri][v].is_some())
                });
                assert_eq!(index.removes(&right, l), removes, "{l:?} {right:?}");
            }
        }
    }

    #[test]
    fn a_break_stops_the_probe() {
        let right: Vec<Binding> = (0..10).map(|i| vec![Some(i % 2), None].into()).collect();
        let mut extra = right.clone();
        extra.push(vec![None, Some(1)].into());
        for right in [right, extra] {
            let index = RowIndex::new(&right, &[0, 1]);
            let mut seen = 0;
            let flow = index.for_each_candidate(&right, &vec![Some(0), None].into(), |_| {
                seen += 1;
                if seen == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            assert!(flow.is_break());
            assert_eq!(seen, 2);
        }
    }

    /// Rows over `width` variables, each bound (with probability 7/8) to a
    /// value below `domain`.
    fn dense_rows(rng: &mut Rng, width: usize, domain: usize, n: usize) -> Vec<Binding> {
        (0..n)
            .map(|_| {
                (0..width)
                    .map(|_| (rng.below(8) != 0).then(|| rng.below(domain) as u32))
                    .collect()
            })
            .collect()
    }

    /// The rows a [`RowIndex`] reports it looked at, by the definition: one
    /// per candidate handed out, plus a group's rows the first time a
    /// strict part of its key is looked up (indexed while the partial
    /// indexes hold at most [`PARTIAL_INDEX_FACTOR`] × rows, scanned each
    /// time past that).
    struct Work {
        /// The groups' keys, in the order of their first rows.
        keys: Vec<Vec<usize>>,
        /// The group of each row.
        group_of: Vec<usize>,
        /// The (group, part) pairs indexed so far.
        indexed: Vec<(usize, Vec<usize>)>,
        /// The entries those indexes hold.
        held: usize,
    }

    impl Work {
        fn new(right: &[Binding], shared: &[usize]) -> Work {
            let mut vars: Vec<usize> = Vec::new();
            for &v in shared {
                if !vars.contains(&v) {
                    vars.push(v);
                }
            }
            let mut keys: Vec<Vec<usize>> = Vec::new();
            let mut group_of = Vec::new();
            for r in right {
                let key: Vec<usize> = vars.iter().copied().filter(|&v| r[v].is_some()).collect();
                let gi = keys.iter().position(|k| *k == key).unwrap_or(keys.len());
                if gi == keys.len() {
                    keys.push(key);
                }
                group_of.push(gi);
            }
            Work {
                keys,
                group_of,
                indexed: Vec::new(),
                held: 0,
            }
        }

        /// The rows of group `gi` a lookup for `l` looks at beyond its
        /// candidates.
        fn lookup(&mut self, gi: usize, l: &Binding) -> u64 {
            let key = &self.keys[gi];
            let part: Vec<usize> = key.iter().copied().filter(|&v| l[v].is_some()).collect();
            if part.is_empty()
                || part.len() == key.len()
                || self.indexed.contains(&(gi, part.clone()))
            {
                return 0;
            }
            let len = self.group_of.iter().filter(|&&g| g == gi).count();
            if self.held + len <= PARTIAL_INDEX_FACTOR * self.group_of.len() {
                self.held += len;
                self.indexed.push((gi, part));
            }
            len as u64
        }

        /// The rows `for_each_candidate` looks at for `l`, `found` of them
        /// handed out.
        fn candidates(&mut self, l: &Binding, found: usize) -> u64 {
            found as u64
                + (0..self.keys.len())
                    .map(|gi| self.lookup(gi, l))
                    .sum::<u64>()
        }

        /// The rows `removes` looks at for `l`: the lookups of the groups
        /// sharing a variable `l` binds, in order, up to the first that has
        /// a candidate, and that candidate.
        fn removes(&mut self, l: &Binding, right: &[Binding]) -> u64 {
            let mut work = 0;
            for gi in 0..self.keys.len() {
                if !self.keys[gi].iter().any(|&v| l[v].is_some()) {
                    continue;
                }
                work += self.lookup(gi, l);
                let key = &self.keys[gi];
                let hit = (0..right.len()).any(|ri| {
                    self.group_of[ri] == gi
                        && key.iter().all(|&v| l[v].is_none() || l[v] == right[ri][v])
                });
                if hit {
                    return work + 1;
                }
            }
            work
        }
    }

    /// K.9: the whole-key indexes chain their rows instead of keeping a
    /// block per key. Over keys of 1 to 6 variables (inline up to
    /// [`INLINE_KEY_VARS`], boxed beyond; listed in any order, one of them
    /// sometimes twice), rows binding mixes of them (several groups) and
    /// values from a small domain (long chains), every probe hands out the
    /// rows a scan finds, ascending, `removes` agrees with the definition,
    /// and both count the rows they looked at as before.
    #[test]
    fn chained_indexes_give_the_scanned_rows_and_count_their_work() {
        let mut rng = Rng(41);
        for k in 1..=6 {
            for _ in 0..150 {
                let width = k + 2;
                let mut vars: Vec<usize> = (0..width).collect();
                for i in (1..width).rev() {
                    vars.swap(i, rng.below(i + 1));
                }
                let mut shared = vars[..k].to_vec();
                if rng.below(4) == 0 {
                    shared.push(shared[rng.below(k)]);
                }
                let domain = 1 + rng.below(3);
                let n = rng.below(48);
                let right = dense_rows(&mut rng, width, domain, n);
                // One more value on the left: some keys match no row.
                let left = dense_rows(&mut rng, width, domain + 1, 24);
                let index = RowIndex::new(&right, &shared);
                let mut work = Work::new(&right, &shared);
                for l in &left {
                    let want = agreeing(&right, &shared, l);
                    let before = index.visited.get();
                    let mut got = Vec::new();
                    let _ = index.for_each_candidate(&right, l, |ri| {
                        got.push(ri);
                        ControlFlow::<()>::Continue(())
                    });
                    assert!(got.windows(2).all(|w| w[0] < w[1]), "{got:?}");
                    assert_eq!(got, want, "k {k}, {shared:?}: {l:?} {right:?}");
                    assert_eq!(
                        index.visited.get() - before,
                        work.candidates(l, got.len()),
                        "k {k}, {shared:?}: {l:?} {right:?}"
                    );
                    let removes = want.iter().any(|&ri| {
                        shared
                            .iter()
                            .any(|&v| l[v].is_some() && right[ri][v].is_some())
                    });
                    let before = index.visited.get();
                    assert_eq!(index.removes(&right, l), removes, "k {k}: {l:?} {right:?}");
                    assert_eq!(
                        index.visited.get() - before,
                        work.removes(l, &right),
                        "k {k}, {shared:?}: {l:?} {right:?}"
                    );
                }
            }
        }
    }

    /// K.9 review: an index whose groups have no key chains nothing, so it
    /// allocates no `next` array (8 bytes per row nothing would read): no
    /// shared variable (an OPTIONAL no left solution shares a variable
    /// with), or no row binding one. One keyed row allocates it whole.
    #[test]
    fn an_index_without_a_keyed_group_chains_nothing() {
        let right: Vec<Binding> = (0..100u32).map(|i| vec![None, Some(i)].into()).collect();
        for shared in [&[][..], &[0][..]] {
            let index = RowIndex::new(&right, shared);
            assert_eq!(index.next.capacity(), 0, "{shared:?}");
            let mut got = Vec::new();
            let _ = index.for_each_candidate(&right, &vec![Some(3), None].into(), |ri| {
                got.push(ri);
                ControlFlow::<()>::Continue(())
            });
            assert_eq!(got, (0..right.len()).collect::<Vec<_>>(), "{shared:?}");
        }
        let mut keyed = right.clone();
        keyed[60][0] = Some(3);
        let index = RowIndex::new(&keyed, &[0]);
        assert_eq!(index.next.len(), keyed.len());
        for x in [3, 4] {
            let l: Binding = vec![Some(x), None].into();
            let mut got = Vec::new();
            let _ = index.for_each_candidate(&keyed, &l, |ri| {
                got.push(ri);
                ControlFlow::<()>::Continue(())
            });
            assert_eq!(got, agreeing(&keyed, &[0], &l), "{l:?}");
        }
    }

    /// Round-3 review: left solutions binding many different parts of the
    /// key build partial indexes only up to the bound (they used to keep
    /// one index of the whole group per part: |right| × parts entries);
    /// past it the group is scanned, with the same candidates.
    #[test]
    fn partial_indexes_hold_at_most_a_few_times_the_rows() {
        let width = 12;
        let key: Vec<usize> = (0..width).collect();
        // Right rows binding every key variable.
        let right: Vec<Binding> = (0..500u32)
            .map(|i| (0..width).map(|v| Some((i + v as u32) % 7)).collect())
            .collect();
        let index = RowIndex::new(&right, &key);
        let mut rng = Rng(5);
        for _ in 0..300 {
            // A left solution binding a random strict part of the key.
            let mut l = Binding::unbound(width);
            for slot in l.iter_mut() {
                if rng.below(2) == 0 {
                    *slot = Some(rng.below(7) as u32);
                }
            }
            l[rng.below(width)] = None;
            let mut got = Vec::new();
            let _ = index.for_each_candidate(&right, &l, |ri| {
                got.push(ri);
                ControlFlow::<()>::Continue(())
            });
            assert_eq!(got, agreeing(&right, &key, &l), "{l:?}");
        }
        assert!(
            index.partial_entries() <= PARTIAL_INDEX_FACTOR * right.len(),
            "{} entries for {} rows",
            index.partial_entries(),
            right.len()
        );
    }

    /// The work of a probe is what it returns: a left solution that leaves
    /// the shared variable unbound visits every row (all agree), one that
    /// binds it visits only its matches — never the whole right side per
    /// left row (the quadratic fallback of review query#10).
    #[test]
    fn a_probe_visits_only_its_candidates() {
        let n = 1000u32;
        // ?k bound in every row but one, ?x private to the right side.
        let mut right: Vec<Binding> = (0..n).map(|i| vec![Some(i), Some(i)].into()).collect();
        right.push(vec![None, Some(7)].into());
        let index = RowIndex::new(&right, &[0]);
        let mut visited = 0usize;
        for i in 0..n {
            let _ = index.for_each_candidate(&right, &vec![Some(i), None].into(), |_| {
                visited += 1;
                ControlFlow::<()>::Continue(())
            });
        }
        // Each bound left row: its own match and the row without ?k.
        assert_eq!(visited, 2 * n as usize);
        let mut all = 0usize;
        let _ = index.for_each_candidate(&right, &Binding::unbound(2), |_| {
            all += 1;
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(all, right.len());
    }
}
