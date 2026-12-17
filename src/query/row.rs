//! [`Binding`], the evaluator's row: one solution's `var index → bound id`
//! (`None` = unbound), as wide as its scope's variable layout, or a
//! SELECT's projected row, one slot per result variable.
//!
//! A row of up to [`INLINE`] slots keeps them inline — in the `Vec<Binding>`,
//! the heap entry or the stack frame that holds the row — and owns no heap
//! block; a wider row keeps them in a `Vec`, as every row did when a row was
//! a `Vec<Option<u32>>`. Most rows are narrow (a WHERE clause binds a few
//! variables), so a cloned, extended or merged row is a copy of 56 bytes
//! instead of a small allocation.
//!
//! Why (K.9): a big query kept one small heap block per solution it held
//! (its rows), allocated between blocks that outlive the query and freed
//! all at once at its end. glibc then held hundreds of thousands of free
//! chunks, and a later request on the same thread paid for sorting or
//! merging them (calls of about 100 ms). Inline rows leave a few large
//! buffers (the row vectors) instead.
//!
//! The row behaves as the `Vec` did wherever the evaluator uses it: it
//! derefs to the slice of its slots (`len`, indexing, `iter`, …), and
//! [`unbound`](Binding::unbound), [`push`](Binding::push) and
//! [`resize`](Binding::resize) set its length as `vec![None; n]` and the
//! `Vec` methods did (nothing else changes a row's length). Equality, hashing
//! and `Debug` are the slice's, so they do not depend on where the slots
//! are kept (and hash as the `Vec` hashed). Nothing may rely on a row's
//! capacity or the address of its slots: they move with the row.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, DerefMut};

/// Rows up to this many slots keep them inline.
///
/// Six covers the WHERE clauses and the group rows of the benchmark kit's
/// queries (one to five variables, aggregates included); a row of six
/// `Option<u32>` slots is 56 bytes, as a narrow `Vec` row was (its 24
/// bytes plus a heap chunk of 32). A wider row costs those 56 bytes plus
/// its `Vec`'s block. A group row has a slot per WHERE variable and two
/// per aggregate under an alias (its hidden column and the alias's), so
/// a grouping over three variables with two aggregates is already wider:
/// one block per group, as before rows were inline (the allocation
/// guard's case (e), `tests/alloc_blocks_per_solution.rs`).
pub(super) const INLINE: usize = 6;

/// A solution row: inline up to [`INLINE`] slots, in a `Vec` above that.
///
/// Invariant: `Inline` exactly when the row has at most [`INLINE`] slots
/// (every constructor and every method that changes the length keeps it),
/// so a row that shrinks back moves inline and frees its block.
#[derive(Clone)]
pub(in crate::query) enum Binding {
    Inline {
        len: u8,
        slots: [Option<u32>; INLINE],
    },
    Heap(Vec<Option<u32>>),
}

// The row's size is what the evaluator's row buffers pay per row: keep it
// at a narrow `Vec` row's footprint.
const _: () = assert!(std::mem::size_of::<Binding>() <= 56);

impl Binding {
    /// A row of `n` unbound slots (what `vec![None; n]` was).
    #[inline]
    pub(super) fn unbound(n: usize) -> Binding {
        if n <= INLINE {
            Binding::Inline {
                len: n as u8,
                slots: [None; INLINE],
            }
        } else {
            Binding::Heap(vec![None; n])
        }
    }

    /// An inline row holding `s` (at most [`INLINE`] slots).
    #[inline]
    fn inline_from(s: &[Option<u32>]) -> Binding {
        debug_assert!(s.len() <= INLINE);
        let mut slots = [None; INLINE];
        slots[..s.len()].copy_from_slice(s);
        Binding::Inline {
            len: s.len() as u8,
            slots,
        }
    }

    /// Appends a slot; the row moves to the heap when it outgrows
    /// [`INLINE`] slots.
    #[inline]
    pub(super) fn push(&mut self, v: Option<u32>) {
        match self {
            Binding::Inline { len, slots } if (*len as usize) < INLINE => {
                slots[*len as usize] = v;
                *len += 1;
            }
            Binding::Inline { slots, .. } => {
                // The capacity a full `Vec` of INLINE slots grows to.
                let mut heap = Vec::with_capacity(2 * INLINE);
                heap.extend_from_slice(slots);
                heap.push(v);
                *self = Binding::Heap(heap);
            }
            Binding::Heap(heap) => heap.push(v),
        }
    }

    /// Makes the row `n` slots long, as `Vec::resize`: new slots hold `v`,
    /// slots past `n` are dropped.
    pub(super) fn resize(&mut self, n: usize, v: Option<u32>) {
        match self {
            Binding::Inline { len, slots } if n <= INLINE => {
                let old = *len as usize;
                if n > old {
                    slots[old..n].fill(v);
                }
                *len = n as u8;
            }
            Binding::Heap(heap) if n > INLINE => heap.resize(n, v),
            Binding::Heap(heap) => *self = Binding::inline_from(&heap[..n]),
            Binding::Inline { len, slots } => {
                let mut heap = Vec::with_capacity(n);
                heap.extend_from_slice(&slots[..*len as usize]);
                heap.resize(n, v);
                *self = Binding::Heap(heap);
            }
        }
    }
}

impl Default for Binding {
    /// The empty row (what `std::mem::take` leaves).
    #[inline]
    fn default() -> Binding {
        Binding::unbound(0)
    }
}

impl Deref for Binding {
    type Target = [Option<u32>];

    #[inline]
    fn deref(&self) -> &[Option<u32>] {
        match self {
            Binding::Inline { len, slots } => &slots[..*len as usize],
            Binding::Heap(heap) => heap,
        }
    }
}

impl DerefMut for Binding {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Option<u32>] {
        match self {
            Binding::Inline { len, slots } => &mut slots[..*len as usize],
            Binding::Heap(heap) => heap,
        }
    }
}

impl PartialEq for Binding {
    #[inline]
    fn eq(&self, other: &Binding) -> bool {
        **self == **other
    }
}

impl Eq for Binding {}

impl Hash for Binding {
    /// The slice's hash (the same as the `Vec`'s).
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state)
    }
}

impl fmt::Debug for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl From<Vec<Option<u32>>> for Binding {
    /// The row holding `v`'s slots (inline when they fit, else `v` itself).
    fn from(v: Vec<Option<u32>>) -> Binding {
        if v.len() <= INLINE {
            Binding::inline_from(&v)
        } else {
            Binding::Heap(v)
        }
    }
}

impl FromIterator<Option<u32>> for Binding {
    fn from_iter<I: IntoIterator<Item = Option<u32>>>(iter: I) -> Binding {
        let mut iter = iter.into_iter();
        let mut slots = [None; INLINE];
        for (len, slot) in slots.iter_mut().enumerate() {
            match iter.next() {
                Some(v) => *slot = v,
                None => {
                    return Binding::Inline {
                        len: len as u8,
                        slots,
                    }
                }
            }
        }
        let Some(next) = iter.next() else {
            return Binding::Inline {
                len: INLINE as u8,
                slots,
            };
        };
        let mut heap = Vec::with_capacity(INLINE + 1 + iter.size_hint().0);
        heap.extend_from_slice(&slots);
        heap.push(next);
        heap.extend(iter);
        Binding::Heap(heap)
    }
}

impl<'a> IntoIterator for &'a Binding {
    type Item = &'a Option<u32>;
    type IntoIter = std::slice::Iter<'a, Option<u32>>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::collections::HashSet;

    fn hash_of<T: Hash + ?Sized>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }

    /// The row and its model hold the same slots, and the row is kept
    /// where its length says (the invariant).
    fn check(b: &Binding, model: &[Option<u32>]) {
        assert_eq!(&**b, model);
        assert_eq!(b.len(), model.len());
        assert_eq!(matches!(b, Binding::Inline { .. }), model.len() <= INLINE);
        assert_eq!(hash_of(b), hash_of(model));
        assert_eq!(hash_of(b), hash_of(&model.to_vec()));
        assert_eq!(format!("{b:?}"), format!("{model:?}"));
    }

    /// A deterministic value stream: slots bound and unbound.
    fn val(i: usize) -> Option<u32> {
        (i % 3 != 1).then_some(i as u32 * 7 + 1)
    }

    #[test]
    fn unbound_and_default_are_vec_none() {
        for n in 0..=2 * INLINE + 1 {
            check(&Binding::unbound(n), &vec![None; n]);
        }
        check(&Binding::default(), &[]);
    }

    #[test]
    fn push_crosses_the_inline_bound_like_a_vec() {
        let mut b = Binding::default();
        let mut model: Vec<Option<u32>> = Vec::new();
        for i in 0..3 * INLINE {
            b.push(val(i));
            model.push(val(i));
            check(&b, &model);
        }
        // Pushing onto a row that started wide and onto one at the bound.
        let mut wide = Binding::unbound(INLINE + 3);
        wide.push(Some(9));
        let mut m = vec![None; INLINE + 3];
        m.push(Some(9));
        check(&wide, &m);
        let mut full = Binding::unbound(INLINE);
        full.push(Some(4));
        let mut m = vec![None; INLINE];
        m.push(Some(4));
        check(&full, &m);
    }

    #[test]
    fn resize_up_and_down_like_a_vec() {
        let lens = [
            0,
            1,
            INLINE - 1,
            INLINE,
            INLINE + 1,
            INLINE + 2,
            2 * INLINE + 3,
        ];
        for &from in &lens {
            for &to in &lens {
                for fill in [None, Some(42)] {
                    let start: Vec<Option<u32>> = (0..from).map(val).collect();
                    let mut b: Binding = start.clone().into();
                    let mut model = start;
                    b.resize(to, fill);
                    model.resize(to, fill);
                    check(&b, &model);
                    // A push after the resize (across the bound from INLINE).
                    b.push(Some(3));
                    model.push(Some(3));
                    check(&b, &model);
                    // Grow again: the slots that come back hold the new
                    // value, not what they held before a shrink.
                    b.resize(to + 3, Some(5));
                    model.resize(to + 3, Some(5));
                    check(&b, &model);
                }
            }
        }
    }

    #[test]
    fn index_writes_and_slice_methods_reach_the_slots() {
        for n in [3, INLINE, INLINE + 4] {
            let mut b = Binding::unbound(n);
            let mut model = vec![None; n];
            for i in (0..n).step_by(2) {
                b[i] = Some(i as u32);
                model[i] = Some(i as u32);
            }
            if let Some(last) = b.last_mut() {
                *last = Some(77);
            }
            *model.last_mut().unwrap() = Some(77);
            check(&b, &model);
            assert_eq!(b.iter().flatten().count(), model.iter().flatten().count());
            let mut seen = Vec::new();
            for slot in &b {
                seen.push(*slot);
            }
            assert_eq!(seen, model);
            assert_eq!(b.get(n), None);
        }
    }

    #[test]
    fn clones_are_independent() {
        for n in [2, INLINE, INLINE + 1, 2 * INLINE] {
            let mut a: Binding = (0..n).map(val).collect();
            let model: Vec<Option<u32>> = (0..n).map(val).collect();
            let mut c = a.clone();
            check(&c, &model);
            c[0] = Some(1000);
            c.push(Some(1));
            check(&a, &model);
            a[n - 1] = Some(2000);
            assert_eq!(c[n - 1], model[n - 1]);
            assert_eq!(c.len(), n + 1);
        }
    }

    #[test]
    fn take_leaves_an_empty_row() {
        for n in [0, INLINE, INLINE + 1] {
            let mut rows: Vec<Binding> = vec![(0..n).map(val).collect()];
            let taken = std::mem::take(&mut rows[0]);
            check(&taken, &(0..n).map(val).collect::<Vec<_>>());
            check(&rows[0], &[]);
        }
    }

    #[test]
    fn from_vec_and_collect_agree_with_the_vec() {
        for n in 0..=2 * INLINE + 1 {
            let model: Vec<Option<u32>> = (0..n).map(val).collect();
            check(&Binding::from(model.clone()), &model);
            check(&model.iter().copied().collect::<Binding>(), &model);
            // An iterator without an exact size hint.
            let filtered: Binding = (0..2 * n).map(val).filter(|v| v.is_some()).collect();
            let fm: Vec<Option<u32>> = (0..2 * n).map(val).filter(|v| v.is_some()).collect();
            check(&filtered, &fm);
        }
    }

    #[test]
    fn eq_and_hash_follow_the_slots_not_the_storage() {
        // The same slots reached two ways: built wide and shrunk back
        // (inline), and built inline directly — and a heap row grown from
        // an inline one against one built wide.
        let mut shrunk = Binding::unbound(INLINE + 2);
        shrunk[0] = Some(1);
        shrunk.resize(3, None);
        let direct: Binding = vec![Some(1), None, None].into();
        assert_eq!(shrunk, direct);
        assert_eq!(hash_of(&shrunk), hash_of(&direct));

        let mut grown: Binding = vec![Some(1)].into();
        grown.resize(INLINE + 1, None);
        let wide = Binding::from({
            let mut v = vec![None; INLINE + 1];
            v[0] = Some(1);
            v
        });
        assert_eq!(grown, wide);
        assert_eq!(hash_of(&grown), hash_of(&wide));

        // Rows of different lengths differ even when the extra slots are
        // unbound; so do different values.
        assert_ne!(Binding::unbound(2), Binding::unbound(3));
        assert_ne!(Binding::unbound(INLINE), Binding::unbound(INLINE + 1));
        assert_ne!(direct, Binding::from(vec![Some(2), None, None]));

        // A set of rows dedups as a set of the same Vecs.
        let mut rows = HashSet::new();
        let mut vecs = HashSet::new();
        for i in 0..200usize {
            let n = i % (2 * INLINE + 2);
            let v: Vec<Option<u32>> = (0..n).map(|j| val((i / 7 + j) % 5)).collect();
            rows.insert(Binding::from(v.clone()));
            vecs.insert(v);
        }
        assert_eq!(rows.len(), vecs.len());
        for v in &vecs {
            assert!(rows.contains(&Binding::from(v.clone())));
        }
    }
}
