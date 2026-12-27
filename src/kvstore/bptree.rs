//! A disk-backed B+ tree (variable-length byte key → variable-length byte value).
//!
//! Corresponds to gStore's `SITree`/`Tree` B+ trees. Nodes live in [`Pager`]
//! pages. Reads never materialize a node: they walk the shared cached page
//! through a zero-copy, bounds-checked [`NodeView`] (a malformed page is an
//! `Err`, never a panic), so a lookup or a range scan copies and allocates
//! nothing per entry. Leaves are linked for ordered range scans, which give the
//! RDF store its prefix lookups (e.g. all `(p, o)` for a subject = prefix scan
//! on SPO).
//!
//! Writes descend through the same views and change the one entry in a copy of
//! its leaf's page (`splice_entry`), which is all there is to do unless the
//! leaf overflows or becomes underfull; an underfull leaf that a sibling can
//! spare an entry for gets it the same way. Only the nodes that take part in a
//! split or a merge are parsed into an in-memory `Node`, changed and written
//! back. Both ways leave the same bytes: a page is always what
//! `Node::serialize` makes of its entries — packed in key order, zeros behind
//! them — so the file does not tell which way wrote it. A malformed page met by
//! a write is an `Err` as well.
//!
//! Both keys and values are byte strings: keys carry composite triple keys or
//! dictionary strings; values carry ids (as bytes) or, for `id → string`, the
//! string itself.
//!
//! Page layout (unchanged since the first version):
//! ```text
//! [is_leaf: u8][link: u32 LE][count: u16 LE] then `count` entries:
//!   leaf:     [klen: u16 LE][key][vlen: u16 LE][value]
//!   internal: [klen: u16 LE][key][child: u32 LE]
//! ```
//! A leaf's `link` is the next leaf (0 = none); an internal node's `link` is
//! its leftmost child, for keys below its first separator.
//!
//! An overflowing node splits by **bytes**: at the middle entry when both
//! halves fit a page (so trees of small entries are laid out as they always
//! were), else where the halves fit. A key is at most [`MAX_KEY_LEN`] bytes
//! (half a node), so an internal node always splits in two; a leaf entry may
//! fill a page, so a leaf splits in up to three.

use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use crate::error::{GStoreError, Result};

use super::pager::{Page, PageId, Pager, Passing, PAGE_SIZE};

/// Deepest descent a read accepts before declaring the tree corrupt (a cycle
/// of child pointers would otherwise loop forever). A 4 KiB-page tree of
/// 12-byte keys is 5 levels deep at a billion entries.
const MAX_DEPTH: usize = 64;

/// Bytes of a node's header: `is_leaf` (1) + `link` (4) + entry count (2).
const NODE_HEADER: usize = 7;
/// Bytes of entries a node holds in one page.
const NODE_ROOM: usize = PAGE_SIZE - NODE_HEADER;

/// The longest key a tree accepts: 2038 bytes. Any key may become a separator
/// in an internal node (`2 + len + 4` bytes); keeping a separator within half
/// a node's room means an overflowing internal node — which received at most
/// two new separators, from a leaf split — always has a separator to move up
/// that leaves both halves non-empty and within a page. A longer key is
/// refused with an error (the reserved `LONG_KEYS` feature would lift this).
pub const MAX_KEY_LEN: usize = NODE_ROOM / 2 - 2 - 4;

fn corrupt(what: &str) -> GStoreError {
    GStoreError::Database(format!("corrupt B+ tree page: {what}"))
}

/// An entry whose recorded sizes are not those of its uniform node. (Out of
/// line: the code that builds the message would keep the readers of keys and
/// entries from being inlined into the loops they serve.)
#[cold]
#[inline(never)]
fn odd_entry() -> GStoreError {
    corrupt("entry size differs from its node's layout")
}

/// The `u16 LE` at `off`, bounds-checked.
#[inline]
fn read_u16_at(page: &[u8], off: usize) -> Result<usize> {
    match page.get(off..off + 2) {
        Some(b) => Ok(u16::from_le_bytes([b[0], b[1]]) as usize),
        None => Err(corrupt("entry header past the page end")),
    }
}

/// The `len` bytes at `off`, bounds-checked.
#[inline]
fn slice_at(page: &[u8], off: usize, len: usize) -> Result<&[u8]> {
    page.get(off..off + len)
        .ok_or_else(|| corrupt("entry past the page end"))
}

/// The `u16 LE` at `off` of a range already checked to be inside the page.
#[inline]
fn u16_in(page: &[u8], off: usize) -> usize {
    u16::from_le_bytes([page[off], page[off + 1]]) as usize
}

/// The smallest key greater than every key that starts with `prefix`
/// (`None` when no such bound exists: an empty or all-`0xFF` prefix). Keys in
/// `[prefix, prefix_upper(prefix))` are exactly the keys with that prefix.
fn prefix_upper(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&b| b != 0xFF)?;
    let mut up = prefix[..=last].to_vec();
    up[last] += 1;
    Some(up)
}

/// How a node's entries are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// Every entry has the same key length (and, in a leaf, value length) —
    /// every node of a fixed-width tree such as SPO — so entry `i` starts at
    /// `7 + i * stride` and the node can be binary-searched. Detection checked
    /// that all `count` entries lie inside the page.
    Uniform {
        stride: usize,
        klen: usize,
        vlen: usize,
    },
    /// Entries of varying size (dictionary trees): walked in order.
    Variable,
}

/// Classify a node (one pass over the entry lengths, no key comparison).
fn detect_layout(page: &[u8], is_leaf: bool, count: usize) -> Layout {
    if count == 0 || page.len() < 9 {
        return Layout::Variable;
    }
    let klen = u16_in(page, 7);
    let (stride, vlen) = if is_leaf {
        match page.get(9 + klen..11 + klen) {
            Some(b) => {
                let vlen = u16::from_le_bytes([b[0], b[1]]) as usize;
                (4 + klen + vlen, vlen)
            }
            None => return Layout::Variable,
        }
    } else {
        (6 + klen, 4)
    };
    if 7 + count * stride > page.len() {
        return Layout::Variable;
    }
    for i in 1..count {
        let at = 7 + i * stride;
        if u16_in(page, at) != klen || (is_leaf && u16_in(page, at + 2 + klen) != vlen) {
            return Layout::Variable;
        }
    }
    Layout::Uniform { stride, klen, vlen }
}

/// The declared entry shape of a fixed-width tree (see
/// [`BTree::with_fixed_shape`]): every key is `klen` bytes and every leaf
/// value `vlen` bytes, in leaves and internal nodes alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    klen: usize,
    vlen: usize,
}

/// Classify a node of a tree with a declared shape in `O(1)`: the entries
/// must fit the page and the first and last entries must carry the declared
/// lengths; otherwise (a malformed page) fall back to [`detect_layout`].
/// Every binary-search probe re-checks its entry's key length as well.
fn shaped_layout(page: &[u8], is_leaf: bool, count: usize, shape: Shape) -> Layout {
    let (stride, vlen) = if is_leaf {
        (4 + shape.klen + shape.vlen, shape.vlen)
    } else {
        (6 + shape.klen, 4)
    };
    let fits = count > 0 && 7 + count * stride <= page.len();
    let entry_ok = |i: usize| {
        let at = 7 + i * stride;
        u16_in(page, at) == shape.klen
            && (!is_leaf || u16_in(page, at + 2 + shape.klen) == shape.vlen)
    };
    if fits && entry_ok(0) && entry_ok(count - 1) {
        Layout::Uniform {
            stride,
            klen: shape.klen,
            vlen,
        }
    } else {
        detect_layout(page, is_leaf, count)
    }
}

/// A position inside a node: entry index and its byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pos {
    idx: usize,
    off: usize,
}

/// The bytes `start..end` one key's entry takes in a leaf (empty, at the place
/// the entry would go, when the leaf does not hold the key), and where the
/// leaf's entries end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    start: usize,
    end: usize,
    used: usize,
}

impl Slot {
    /// Whether the leaf holds the key.
    fn occupied(&self) -> bool {
        self.end > self.start
    }

    /// The bytes the leaf holds once an entry of `len` bytes takes the slot.
    fn used_with(&self, len: usize) -> usize {
        self.used - (self.end - self.start) + len
    }
}

/// The bytes of a leaf entry.
fn leaf_entry_len(key: &[u8], val: &[u8]) -> usize {
    2 + key.len() + 2 + val.len()
}

/// Put `entry` (or nothing) into `slot` of the leaf `page` and move the entries
/// behind it. The leaf must be one [`NodeView::slot`] found well-formed, and
/// the result must fit the page. Leaves the bytes `Node::serialize` writes for
/// the same entries.
fn splice_entry(page: &mut Page, slot: Slot, entry: Option<(&[u8], &[u8])>) {
    let at = slot.start..slot.end;
    let mut count = u16_in(page, 5) - usize::from(slot.occupied());
    match entry {
        None => splice(page, at, slot.used, &[]),
        Some((key, val)) => {
            let klen = (key.len() as u16).to_le_bytes();
            let vlen = (val.len() as u16).to_le_bytes();
            splice(page, at, slot.used, &[&klen, key, &vlen, val]);
            count += 1;
        }
    }
    set_leaf_len(page, count);
}

/// Replace the bytes `old` of a node whose entries end at `used` by `new`,
/// moving what follows them. Nothing but zeros is left behind the entries.
fn splice(page: &mut Page, old: Range<usize>, used: usize, new: &[&[u8]]) {
    let len: usize = new.iter().map(|part| part.len()).sum();
    page.copy_within(old.end..used, old.start + len);
    let mut at = old.start;
    for part in new {
        page[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    }
    page[used - old.len() + len..].fill(0);
}

/// Write a leaf's flag and number of entries.
fn set_leaf_len(page: &mut Page, count: usize) {
    page[0] = 1;
    page[5..7].copy_from_slice(&(count as u16).to_le_bytes());
}

/// A zero-copy view of one node page: the header and the entry layout are
/// decoded eagerly, entries on access. Every access is bounds-checked, so a
/// malformed page yields `Err`, never a panic. Nodes whose entries all have
/// the same size are binary-searched.
#[derive(Clone, Copy)]
pub struct NodeView<'a> {
    page: &'a [u8],
    is_leaf: bool,
    link: PageId,
    count: usize,
    layout: Layout,
}

impl<'a> NodeView<'a> {
    /// View `page` (normally a whole [`PAGE_SIZE`] page).
    pub fn new(page: &'a [u8]) -> Result<NodeView<'a>> {
        NodeView::with_shape(page, None)
    }

    /// View a page of a tree whose entry shape may be declared.
    fn with_shape(page: &'a [u8], shape: Option<Shape>) -> Result<NodeView<'a>> {
        if page.len() < 7 {
            return Err(corrupt("shorter than a node header"));
        }
        let is_leaf = page[0] != 0;
        let count = u16::from_le_bytes([page[5], page[6]]) as usize;
        let layout = match shape {
            Some(shape) => shaped_layout(page, is_leaf, count, shape),
            None => detect_layout(page, is_leaf, count),
        };
        Ok(NodeView {
            page,
            is_leaf,
            link: u32::from_le_bytes([page[1], page[2], page[3], page[4]]),
            count,
            layout,
        })
    }

    /// Whether this is a leaf.
    pub fn is_leaf(&self) -> bool {
        self.is_leaf
    }

    /// Leaf: the next leaf (0 = none). Internal: the leftmost child.
    pub fn link(&self) -> PageId {
        self.link
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the node has no entries.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The entries in order.
    pub fn entries(&self) -> Entries<'a> {
        Entries {
            page: self.page,
            off: 7,
            left: self.count,
            is_leaf: self.is_leaf,
        }
    }

    /// Key `i` of a uniform node. The entry lies inside the page (layout
    /// detection checked `7 + count * stride`); its recorded key length is
    /// re-checked here, so a page that only looks uniform is an error.
    // Always inlined: every search and scan of a tree reads its keys here, and
    // as a call it costs more than the comparison it is made for.
    #[inline(always)]
    fn ukey(&self, stride: usize, klen: usize, i: usize) -> Result<&'a [u8]> {
        let at = 7 + i * stride;
        if u16_in(self.page, at) != klen {
            return Err(odd_entry());
        }
        Ok(&self.page[at + 2..at + 2 + klen])
    }

    /// Entry `i` of a uniform leaf (see [`ukey`](Self::ukey)).
    #[inline]
    fn ukv(
        &self,
        stride: usize,
        klen: usize,
        vlen: usize,
        i: usize,
    ) -> Result<(&'a [u8], &'a [u8])> {
        let at = 7 + i * stride;
        if u16_in(self.page, at) != klen || u16_in(self.page, at + 2 + klen) != vlen {
            return Err(odd_entry());
        }
        Ok((
            &self.page[at + 2..at + 2 + klen],
            &self.page[at + 4 + klen..at + 4 + klen + vlen],
        ))
    }

    /// Leaf: the first index in `from + 1 .. to` whose key does not share the
    /// first `LEN` bytes of the key at `from` (`to` when all do). The keys of
    /// a node ascend, so those that share them follow each other: the end is
    /// found by doubling steps and a binary search, in about twice the
    /// logarithm of the run's length. (`LEN` is a constant so that the
    /// comparison is two loads and not a call of `memcmp`.)
    fn run_end<const LEN: usize>(
        &self,
        stride: usize,
        klen: usize,
        from: usize,
        to: usize,
    ) -> Result<usize> {
        let head = &self.ukey(stride, klen, from)?[..LEN];
        let shares = |i: usize| -> Result<bool> { Ok(&self.ukey(stride, klen, i)?[..LEN] == head) };
        // `lo` shares the bytes; `hi` does not, or is `to`.
        let (mut lo, mut step) = (from, 1);
        let mut hi = loop {
            let next = lo.saturating_add(step);
            if next >= to {
                break to;
            }
            if !shares(next)? {
                break next;
            }
            lo = next;
            step *= 2;
        };
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if shares(mid)? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(hi)
    }

    /// The first position whose key is `> key` (`past_equal`) or `>= key`.
    /// Binary search on a uniform node, a walk on a variable one.
    fn search(&self, key: &[u8], past_equal: bool) -> Result<Pos> {
        let goes_left = |k: &[u8]| if past_equal { k <= key } else { k < key };
        match self.layout {
            Layout::Uniform { stride, klen, .. } => {
                let (mut lo, mut hi) = (0, self.count);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if goes_left(self.ukey(stride, klen, mid)?) {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                Ok(Pos {
                    idx: lo,
                    off: 7 + lo * stride,
                })
            }
            Layout::Variable => {
                let mut it = self.entries();
                let mut idx = 0;
                while let Some(k) = it.peek_key()? {
                    if !goes_left(k) {
                        break;
                    }
                    it.skip()?;
                    idx += 1;
                }
                Ok(Pos { idx, off: it.off })
            }
        }
    }

    /// Whether the last key of a uniform node is `< key` (`None` for an
    /// empty or variable-layout node, where finding the last key is a walk).
    fn last_key_below(&self, key: &[u8]) -> Result<Option<bool>> {
        match self.layout {
            Layout::Uniform { stride, klen, .. } if self.count > 0 => {
                Ok(Some(self.ukey(stride, klen, self.count - 1)? < key))
            }
            _ => Ok(None),
        }
    }

    /// Leaf: the position of the first key `>= key`.
    fn lower_bound(&self, key: &[u8]) -> Result<Pos> {
        self.search(key, false)
    }

    /// Internal node: the child to descend into for `key` (the child after the
    /// last separator `<= key`, or the leftmost child).
    pub fn child_for(&self, key: &[u8]) -> Result<PageId> {
        Ok(self.child_at(key)?.1)
    }

    /// Internal node: the child to descend into for `key` with its index
    /// among the node's children, 0 being the leftmost.
    fn child_at(&self, key: &[u8]) -> Result<(usize, PageId)> {
        if self.is_leaf {
            return Err(corrupt("child lookup on a leaf"));
        }
        let at = self.search(key, true)?;
        if at.idx == 0 {
            return Ok((0, self.link));
        }
        // Entry `idx - 1` ends where entry `idx` starts.
        Ok((at.idx, self.child_ending_at(at.off)?))
    }

    /// Leaf: the bytes of `key`'s entry, or where they would go. Walks a
    /// variable leaf to its end, so with a view that classified the node by
    /// all its entries ([`new`](Self::new), not by a declared shape) every
    /// entry of the leaf is known to lie inside the page.
    fn slot(&self, key: &[u8]) -> Result<Slot> {
        if !self.is_leaf {
            return Err(corrupt("entry lookup on an internal node"));
        }
        if let Layout::Uniform { stride, klen, .. } = self.layout {
            let at = self.lower_bound(key)?;
            let present = at.idx < self.count && self.ukey(stride, klen, at.idx)? == key;
            return Ok(Slot {
                start: at.off,
                end: at.off + if present { stride } else { 0 },
                used: NODE_HEADER + self.count * stride,
            });
        }
        let mut it = self.entries();
        let (mut start, mut end) = (None, None);
        while let Some(k) = it.peek_key()? {
            let from = it.off;
            it.skip()?;
            if start.is_none() && k >= key {
                start = Some(from);
                end = (k == key).then_some(it.off);
            }
        }
        let start = start.unwrap_or(it.off);
        Ok(Slot {
            start,
            end: end.unwrap_or(start),
            used: it.off,
        })
    }

    /// The bytes entry `i` takes in the page.
    fn entry(&self, i: usize) -> Result<Range<usize>> {
        if i >= self.count {
            return Err(corrupt("entry count"));
        }
        if let Layout::Uniform { stride, .. } = self.layout {
            let at = NODE_HEADER + i * stride;
            return Ok(at..at + stride);
        }
        let mut it = self.entries();
        for _ in 0..i {
            it.skip()?;
        }
        let at = it.off;
        it.skip()?;
        Ok(at..it.off)
    }

    /// Where the node's entries end: its size in bytes, header included.
    fn used(&self) -> Result<usize> {
        match self.count {
            0 => Ok(NODE_HEADER),
            n => Ok(self.entry(n - 1)?.end),
        }
    }

    /// Internal node: child `i` among all its children, 0 being the leftmost.
    fn child(&self, i: usize) -> Result<PageId> {
        match i {
            0 => Ok(self.link),
            _ => self.child_ending_at(self.entry(i - 1)?.end),
        }
    }

    /// Internal node: the child of the entry that ends at `end` (an entry ends
    /// with its child).
    fn child_ending_at(&self, end: usize) -> Result<PageId> {
        let c = slice_at(self.page, end - 4, 4)?;
        Ok(u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
    }

    /// Leaf: hand entries `from .. to` (`to` an index) to `f` in order.
    fn visit(
        &self,
        from: Pos,
        to: usize,
        f: &mut impl FnMut(&'a [u8], &'a [u8]) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>> {
        match self.layout {
            Layout::Uniform { stride, klen, vlen } => {
                for i in from.idx..to.min(self.count) {
                    let (k, v) = self.ukv(stride, klen, vlen, i)?;
                    if f(k, v).is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            Layout::Variable => {
                let mut it = Entries {
                    page: self.page,
                    off: from.off,
                    left: self.count.saturating_sub(from.idx),
                    is_leaf: true,
                };
                for _ in from.idx..to {
                    let Some((k, v)) = it.next_kv()? else {
                        break;
                    };
                    if f(k, v).is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// A cursor over a node's entries (see [`NodeView::entries`]).
#[derive(Clone, Copy)]
pub struct Entries<'a> {
    page: &'a [u8],
    off: usize,
    left: usize,
    is_leaf: bool,
}

impl<'a> Entries<'a> {
    /// Leaf: the next `(key, value)`.
    pub fn next_kv(&mut self) -> Result<Option<(&'a [u8], &'a [u8])>> {
        if self.left == 0 {
            return Ok(None);
        }
        if !self.is_leaf {
            return Err(corrupt("key/value read on an internal node"));
        }
        let klen = read_u16_at(self.page, self.off)?;
        let key = slice_at(self.page, self.off + 2, klen)?;
        let voff = self.off + 2 + klen;
        let vlen = read_u16_at(self.page, voff)?;
        let val = slice_at(self.page, voff + 2, vlen)?;
        self.off = voff + 2 + vlen;
        self.left -= 1;
        Ok(Some((key, val)))
    }

    /// Internal: the next `(separator, child)`.
    pub fn next_child(&mut self) -> Result<Option<(&'a [u8], PageId)>> {
        if self.left == 0 {
            return Ok(None);
        }
        if self.is_leaf {
            return Err(corrupt("child read on a leaf"));
        }
        let klen = read_u16_at(self.page, self.off)?;
        let key = slice_at(self.page, self.off + 2, klen)?;
        let c = slice_at(self.page, self.off + 2 + klen, 4)?;
        self.off += 2 + klen + 4;
        self.left -= 1;
        Ok(Some((key, u32::from_le_bytes([c[0], c[1], c[2], c[3]]))))
    }

    /// Step over one entry of either kind.
    fn skip(&mut self) -> Result<()> {
        if self.is_leaf {
            self.next_kv().map(|_| ())
        } else {
            self.next_child().map(|_| ())
        }
    }

    /// The key of the next entry without consuming it.
    fn peek_key(&self) -> Result<Option<&'a [u8]>> {
        if self.left == 0 {
            return Ok(None);
        }
        let klen = read_u16_at(self.page, self.off)?;
        slice_at(self.page, self.off + 2, klen).map(Some)
    }
}

/// A forward cursor over a tree's leaf entries, holding the current leaf as a
/// shared page (see [`BTree::cursor_ge`]). Each step is zero-copy; moving to
/// the next leaf costs one cache lookup.
pub struct LeafCursor {
    page: Option<Arc<Page>>,
    layout: Layout,
    /// The tree's declared entry shape, for the leaves still to come.
    shape: Option<Shape>,
    off: usize,
    left: usize,
    next_leaf: PageId,
    /// Leaves visited, to detect a cyclic leaf chain in a corrupt file.
    hops: u64,
}

impl LeafCursor {
    fn empty() -> LeafCursor {
        LeafCursor {
            page: None,
            layout: Layout::Variable,
            shape: None,
            off: 7,
            left: 0,
            next_leaf: 0,
            hops: 0,
        }
    }

    /// Move forward, within the current leaf, to its first remaining entry
    /// whose key is `>= key`, by a binary search (a uniform leaf; the per-
    /// thread SPO cursor of a disk store can use it instead of stepping
    /// entry by entry). `Ok(true)`: the next [`next_entry`](Self::next_entry)
    /// returns that entry (the cursor never moves backwards: if its next
    /// entry is already `>= key` it stays). `Ok(false)`: the leaf cannot
    /// answer — every remaining entry is `< key`, the cursor is exhausted or
    /// the leaf is not uniform — and the cursor is unchanged; the caller
    /// seeks from the root ([`BTree::cursor_ge`]).
    pub fn seek_in_leaf(&mut self, key: &[u8]) -> Result<bool> {
        let (Some(page), Layout::Uniform { stride, klen, .. }) =
            (self.page.as_deref(), self.layout)
        else {
            return Ok(false);
        };
        if self.left == 0 {
            return Ok(false);
        }
        let page = &page[..];
        let key_at = |i: usize| -> Result<&[u8]> {
            let at = self.off + i * stride;
            if u16_in(page, at) != klen {
                return Err(odd_entry());
            }
            Ok(&page[at + 2..at + 2 + klen])
        };
        if key_at(self.left - 1)? < key {
            return Ok(false);
        }
        // The first remaining entry `>= key` (the last one is).
        let (mut lo, mut hi) = (0, self.left - 1);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if key_at(mid)? < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.off += lo * stride;
        self.left -= lo;
        Ok(true)
    }

    /// Whether every entry of the current leaf was handed out.
    pub(super) fn at_leaf_end(&self) -> bool {
        self.left == 0
    }

    /// Hand the next keys of the current leaf, or of the next one when none is
    /// left in it, to `f`: at most `most` of them. How many it was; 0 at the
    /// end of the tree. (For a reader of many keys of one length, `K`, without
    /// values: a leaf is checked once, not at each of its keys, and what the
    /// entries of the usual leaf take is known to the compiler.)
    pub(super) fn keys_of_leaf<const K: usize>(
        &mut self,
        pager: &Pager,
        most: usize,
        mut f: impl FnMut(&[u8; K]),
    ) -> Result<usize> {
        let sized =
            |key: &[u8]| <[u8; K]>::try_from(key).map_err(|_| corrupt("a key of the wrong length"));
        let Some((key, _)) = self.next_entry(pager)? else {
            return Ok(0);
        };
        f(&sized(key)?);
        let more = self.left.min(most.saturating_sub(1));
        let stride = 2 + K + 2;
        let usual = |layout| matches!(layout, Layout::Uniform { klen, vlen: 0, .. } if klen == K);
        if let Some(page) = self.page.as_deref().filter(|_| usual(self.layout)) {
            let entries = &page[self.off..self.off + more * stride];
            for entry in entries.chunks_exact(stride) {
                if u16_in(entry, 0) != K || u16_in(entry, 2 + K) != 0 {
                    return Err(corrupt("entry size differs from its node's layout"));
                }
                f(&sized(&entry[2..2 + K])?);
            }
            self.off += more * stride;
            self.left -= more;
        } else {
            for _ in 0..more {
                let (key, _) = self
                    .next_entry(pager)?
                    .ok_or_else(|| corrupt("entry count"))?;
                f(&sized(key)?);
            }
        }
        Ok(1 + more)
    }

    /// The next `(key, value)` in key order, or `None` at the end of the tree.
    pub fn next_entry<'s>(&'s mut self, pager: &Pager) -> Result<Option<(&'s [u8], &'s [u8])>> {
        while self.left == 0 {
            if self.next_leaf == 0 {
                return Ok(None);
            }
            self.hops += 1;
            if self.hops > u64::from(pager.page_count()) {
                return Err(corrupt("cyclic leaf chain"));
            }
            let page = pager.read_page_shared(self.next_leaf)?;
            let view = NodeView::with_shape(&page[..], self.shape)?;
            if !view.is_leaf() {
                return Err(corrupt("leaf chain reaches an internal node"));
            }
            self.next_leaf = view.link();
            self.left = view.len();
            self.layout = view.layout;
            self.off = 7;
            self.page = Some(page);
        }
        let Some(page) = self.page.as_deref() else {
            return Ok(None);
        };
        let page = &page[..];
        match self.layout {
            Layout::Uniform { stride, klen, vlen } => {
                let at = self.off;
                if u16_in(page, at) != klen || u16_in(page, at + 2 + klen) != vlen {
                    return Err(odd_entry());
                }
                self.off += stride;
                self.left -= 1;
                Ok(Some((
                    &page[at + 2..at + 2 + klen],
                    &page[at + 4 + klen..at + 4 + klen + vlen],
                )))
            }
            Layout::Variable => {
                let mut it = Entries {
                    page,
                    off: self.off,
                    left: self.left,
                    is_leaf: true,
                };
                let (k, v) = it.next_kv()?.ok_or_else(|| corrupt("entry count"))?;
                self.off = it.off;
                self.left = it.left;
                Ok(Some((k, v)))
            }
        }
    }
}

/// A handle to one B+ tree, rooted at a [`Pager`] header slot. The handle is a
/// plain slot index (the tree itself lives in pager pages), so it is `Copy` —
/// cheap to hand a duplicate to e.g. the out-of-core dictionary backend.
#[derive(Clone, Copy)]
pub struct BTree {
    root_slot: usize,
    /// Declared fixed entry shape (see [`with_fixed_shape`](Self::with_fixed_shape)).
    shape: Option<Shape>,
}

/// An in-memory view of a node page.
struct Node {
    is_leaf: bool,
    /// Leaf: next leaf page (0 = none). Internal: leftmost child (`child0`).
    link: PageId,
    /// Leaf: keys. Internal: separator keys.
    keys: Vec<Vec<u8>>,
    /// Leaf: values (parallel to `keys`).
    vals: Vec<Vec<u8>>,
    /// Internal: children for keys `>= separator` (parallel to `keys`);
    /// `link` is `child0` for keys `< keys[0]`.
    children: Vec<PageId>,
}

impl Node {
    fn leaf() -> Node {
        Node {
            is_leaf: true,
            link: 0,
            keys: Vec::new(),
            vals: Vec::new(),
            children: Vec::new(),
        }
    }

    /// Serialized byte size of this node.
    fn size(&self) -> usize {
        let mut n = 1 + 4 + 2; // is_leaf + link + count
        for (i, k) in self.keys.iter().enumerate() {
            n += 2 + k.len();
            if self.is_leaf {
                n += 2 + self.vals[i].len();
            } else {
                n += 4;
            }
        }
        n
    }

    fn serialize(&self) -> [u8; PAGE_SIZE] {
        let mut buf = [0u8; PAGE_SIZE];
        buf[0] = self.is_leaf as u8;
        buf[1..5].copy_from_slice(&self.link.to_le_bytes());
        buf[5..7].copy_from_slice(&(self.keys.len() as u16).to_le_bytes());
        let mut off = 7;
        for (i, k) in self.keys.iter().enumerate() {
            buf[off..off + 2].copy_from_slice(&(k.len() as u16).to_le_bytes());
            off += 2;
            buf[off..off + k.len()].copy_from_slice(k);
            off += k.len();
            if self.is_leaf {
                let v = &self.vals[i];
                buf[off..off + 2].copy_from_slice(&(v.len() as u16).to_le_bytes());
                off += 2;
                buf[off..off + v.len()].copy_from_slice(v);
                off += v.len();
            } else {
                buf[off..off + 4].copy_from_slice(&self.children[i].to_le_bytes());
                off += 4;
            }
        }
        buf
    }

    /// Decode a page. Entries past the page end (a malformed page) are an
    /// error.
    fn parse(page: &Page) -> Result<Node> {
        #[cfg(test)]
        tests::NODES_PARSED.with(|n| n.set(n.get() + 1));
        let is_leaf = is_leaf_page(page);
        let count = u16_in(page, 5);
        let mut it = Entries {
            page,
            off: NODE_HEADER,
            left: count,
            is_leaf,
        };
        let mut node = Node {
            is_leaf,
            link: u32::from_le_bytes([page[1], page[2], page[3], page[4]]),
            keys: Vec::with_capacity(count),
            vals: Vec::new(),
            children: Vec::new(),
        };
        if is_leaf {
            node.vals.reserve(count);
            while let Some((k, v)) = it.next_kv()? {
                node.keys.push(k.to_vec());
                node.vals.push(v.to_vec());
            }
        } else {
            node.children.reserve(count);
            while let Some((k, c)) = it.next_child()? {
                node.keys.push(k.to_vec());
                node.children.push(c);
            }
        }
        Ok(node)
    }

    /// Internal: the full child vector `[child0, children…]` (`child0` == `link`),
    /// of length `keys.len() + 1`.
    fn children_vec(&self) -> Vec<PageId> {
        let mut v = Vec::with_capacity(self.children.len() + 1);
        v.push(self.link);
        v.extend_from_slice(&self.children);
        v
    }

    /// Append the entries of the right sibling `right`; `sep` is the separator
    /// between the two (a leaf does not need it: its keys carry their values).
    fn absorb(&mut self, sep: Vec<u8>, right: Node) {
        if self.is_leaf {
            self.link = right.link;
        } else {
            self.keys.push(sep);
            self.children.push(right.link);
        }
        self.keys.extend(right.keys);
        self.vals.extend(right.vals);
        self.children.extend(right.children);
    }
}

/// The outcome of inserting into a subtree: the new right siblings a split
/// produced, in key order, each with the separator that routes to it (empty:
/// no split). The parent inserts them all.
type Split = Vec<(Vec<u8>, PageId)>;

/// A non-root node holding fewer than this many serialized bytes is "underfull"
/// after a delete and triggers rebalancing (borrow from a sibling, else merge).
/// 25% fill mirrors the classic half-merge / quarter-borrow B+ tree policy while
/// staying robust to gStore's variable-length keys.
const UNDERFLOW_BYTES: usize = PAGE_SIZE / 4;

impl BTree {
    pub fn new(root_slot: usize) -> BTree {
        BTree {
            root_slot,
            shape: None,
        }
    }

    /// A tree whose every key is `key_len` bytes and every value `val_len`
    /// bytes (the triple and quad indexes: 12- or 16-byte keys, empty values).
    /// Reads then classify each node in `O(1)` and binary-search it; a page
    /// that does not match the shape is still read correctly (or reported
    /// corrupt), never misread; a write to a leaf that does not is an error.
    /// The on-disk format is the same as for
    /// [`new`](Self::new); the shape is a promise about the data the caller
    /// stores, which [`insert`](Self::insert) enforces.
    pub fn with_fixed_shape(root_slot: usize, key_len: usize, val_len: usize) -> BTree {
        BTree {
            root_slot,
            shape: Some(Shape {
                klen: key_len,
                vlen: val_len,
            }),
        }
    }

    /// A zero-copy view of one of this tree's pages.
    fn view<'p>(&self, page: &'p [u8]) -> Result<NodeView<'p>> {
        NodeView::with_shape(page, self.shape)
    }

    /// A view of the leaf `page` for a write to it, which would otherwise make
    /// a damaged leaf look sound: classified by all its entries, not by its
    /// ends as [`view`](Self::view) does, and of the declared shape if the tree
    /// has one.
    fn leaf_to_write<'p>(&self, page: &'p Page) -> Result<NodeView<'p>> {
        let view = NodeView::new(page)?;
        match (self.shape, view.layout) {
            (Some(shape), Layout::Uniform { klen, vlen, .. })
                if (klen, vlen) == (shape.klen, shape.vlen) =>
            {
                Ok(view)
            }
            (Some(_), _) if !view.is_empty() => {
                Err(corrupt("entry size differs from its tree's shape"))
            }
            _ => Ok(view),
        }
    }

    fn root(&self, pager: &Pager) -> PageId {
        pager.root(self.root_slot) as PageId
    }

    fn set_root(&self, pager: &mut Pager, id: PageId) {
        pager.set_root(self.root_slot, id as u64);
    }

    /// Insert or replace `key → val`.
    pub fn insert(&self, pager: &mut Pager, key: &[u8], val: &[u8]) -> Result<()> {
        // A single entry must fit within one page: a leaf node reserves 7 bytes
        // of header (is_leaf + link + count) plus a 2-byte length prefix for the
        // key and another for the value. And a key must fit half a node, so the
        // separators it may become never block an internal split (see
        // MAX_KEY_LEN). Reject an oversized entry up front, before any page
        // changes.
        if NODE_HEADER + 2 + key.len() + 2 + val.len() > PAGE_SIZE {
            return Err(GStoreError::Serialize(format!(
                "B+ tree entry ({}-byte key + {}-byte value) too large for a {PAGE_SIZE}-byte page",
                key.len(),
                val.len()
            )));
        }
        if key.len() > MAX_KEY_LEN {
            return Err(GStoreError::Serialize(format!(
                "B+ tree key of {} bytes exceeds the {MAX_KEY_LEN}-byte key limit",
                key.len()
            )));
        }
        if let Some(shape) = self.shape {
            if key.len() != shape.klen || val.len() != shape.vlen {
                return Err(GStoreError::Serialize(format!(
                    "B+ tree entry ({}-byte key + {}-byte value) does not match the tree's \
                     fixed {}-byte keys and {}-byte values",
                    key.len(),
                    val.len(),
                    shape.klen,
                    shape.vlen
                )));
            }
        }
        let root = self.root(pager);
        if root == 0 {
            let id = pager.alloc()?;
            let mut leaf = Node::leaf();
            leaf.keys.push(key.to_vec());
            leaf.vals.push(val.to_vec());
            write_node(pager, id, &leaf)?;
            self.set_root(pager, id);
            return Ok(());
        }
        let splits = self.insert_rec(pager, root, 0, key, val)?;
        if !splits.is_empty() {
            let new_root = pager.alloc()?;
            let (keys, children) = splits.into_iter().unzip();
            let node = Node {
                is_leaf: false,
                link: root,
                keys,
                vals: Vec::new(),
                children,
            };
            write_node(pager, new_root, &node)?;
            self.set_root(pager, new_root);
        }
        Ok(())
    }

    /// Insert into the subtree at `page`, `depth` levels below the root. The
    /// leaf is changed in place when the entry fits it; nodes are parsed only
    /// for a split.
    fn insert_rec(
        &self,
        pager: &mut Pager,
        page: PageId,
        depth: usize,
        key: &[u8],
        val: &[u8],
    ) -> Result<Split> {
        check_depth(depth)?;
        let shared = pager.read_page_shared(page)?;
        if is_leaf_page(&shared) {
            let slot = self.leaf_to_write(&shared)?.slot(key)?;
            if slot.used_with(leaf_entry_len(key, val)) <= PAGE_SIZE {
                return edit_leaf(pager, page, shared, slot, Some((key, val))).map(|()| Vec::new());
            }
            let mut node = Node::parse(&shared)?;
            match node.keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                Ok(i) => node.vals[i] = val.to_vec(),
                Err(i) => {
                    node.keys.insert(i, key.to_vec());
                    node.vals.insert(i, val.to_vec());
                }
            }
            drop(shared);
            return self.split_leaf(pager, page, node);
        }
        let (pos, child) = self.view(&shared[..])?.child_at(key)?;
        let splits = self.insert_rec(pager, child, depth + 1, key, val)?;
        if splits.is_empty() {
            return Ok(splits);
        }
        let mut node = Node::parse(&shared)?;
        drop(shared);
        for (j, (sep, right)) in splits.into_iter().enumerate() {
            node.keys.insert(pos + j, sep);
            node.children.insert(pos + j, right);
        }
        if node.size() <= PAGE_SIZE {
            pager.write_page(page, &node.serialize())?;
            Ok(Vec::new())
        } else {
            self.split_internal(pager, page, node)
        }
    }

    /// Split an overflowing leaf into two leaves — or three, when an entry
    /// that nearly fills a page landed between two that together fill one —
    /// each within a page (see [`leaf_cuts`]).
    fn split_leaf(&self, pager: &mut Pager, page: PageId, mut node: Node) -> Result<Split> {
        let sizes: Vec<usize> = (0..node.keys.len())
            .map(|i| boundary_bytes(&node, i))
            .collect();
        let cuts = leaf_cuts(&sizes).ok_or_else(|| {
            GStoreError::Serialize(format!(
                "B+ tree leaf entry too large for a {PAGE_SIZE}-byte page"
            ))
        })?;
        // Detach the new right siblings (last first, so the cut indexes hold).
        let mut rights = Vec::with_capacity(cuts.len());
        for &cut in cuts.iter().rev() {
            rights.push(Node {
                is_leaf: true,
                link: 0,
                keys: node.keys.split_off(cut),
                vals: node.vals.split_off(cut),
                children: Vec::new(),
            });
        }
        rights.reverse();
        let ids = rights
            .iter()
            .map(|_| pager.alloc())
            .collect::<Result<Vec<PageId>>>()?;
        // Chain the leaves: node → rights… → the node's old next leaf.
        let mut next = node.link;
        for (right, &id) in rights.iter_mut().zip(&ids).rev() {
            right.link = next;
            next = id;
        }
        node.link = next;
        for (right, &id) in rights.iter().zip(&ids) {
            write_node(pager, id, right)?;
        }
        write_node(pager, page, &node)?;
        Ok(rights
            .into_iter()
            .zip(ids)
            .map(|(right, id)| (right.keys[0].clone(), id))
            .collect())
    }

    /// Split an overflowing internal node in two around one separator, which
    /// moves up (see [`internal_cut`]). A node that cannot be split that way
    /// (separators longer than [`MAX_KEY_LEN`], from an older file) is an
    /// error, never a node past its page or one without separators.
    fn split_internal(&self, pager: &mut Pager, page: PageId, mut node: Node) -> Result<Split> {
        let sizes: Vec<usize> = (0..node.keys.len())
            .map(|i| boundary_bytes(&node, i))
            .collect();
        let mid = internal_cut(&sizes).ok_or_else(|| {
            GStoreError::Serialize(format!(
                "B+ tree separator keys too large to split a node into {PAGE_SIZE}-byte pages"
            ))
        })?;
        let sep = node.keys[mid].clone();
        let right_keys = node.keys.split_off(mid + 1);
        let right_children = node.children.split_off(mid + 1);
        node.keys.pop(); // median separator moves up
        let right_child0 = node.children.pop().unwrap();
        let right_id = pager.alloc()?;
        let right = Node {
            is_leaf: false,
            link: right_child0,
            keys: right_keys,
            vals: Vec::new(),
            children: right_children,
        };
        write_node(pager, right_id, &right)?;
        write_node(pager, page, &node)?;
        Ok(vec![(sep, right_id)])
    }

    /// Descend from the root to the leaf whose key range holds `key`. `None`
    /// for an empty tree. Zero-copy: every level is a [`NodeView`] over the
    /// shared cached page.
    fn leaf_for(&self, pager: &Pager, key: &[u8]) -> Result<Option<(PageId, Arc<Page>)>> {
        let mut id = self.root(pager);
        if id == 0 {
            return Ok(None);
        }
        for _ in 0..MAX_DEPTH {
            let page = pager.read_page_shared(id)?;
            let next = {
                let view = self.view(&page[..])?;
                if view.is_leaf() {
                    None
                } else {
                    Some(view.child_for(key)?)
                }
            };
            match next {
                None => return Ok(Some((id, page))),
                Some(child) => id = child,
            }
        }
        Err(corrupt("tree deeper than the depth limit (a cycle?)"))
    }

    /// Look up the value for `key` and hand it to `f` without copying it.
    /// Read-only (`&Pager`), so it can run under a shared
    /// [`std::sync::RwLock`] read guard concurrently with other readers.
    pub fn get_with<R>(
        &self,
        pager: &Pager,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let Some((_, page)) = self.leaf_for(pager, key)? else {
            return Ok(None);
        };
        let view = self.view(&page[..])?;
        let at = view.lower_bound(key)?;
        let mut hit = None;
        let _stopped = view.visit(at, at.idx + 1, &mut |k, v| {
            if k == key {
                hit = Some(v);
            }
            ControlFlow::Break(())
        })?;
        Ok(hit.map(f))
    }

    /// Look up the value for `key` (an owned copy; see
    /// [`get_with`](Self::get_with) for the zero-copy form). Read-only.
    pub fn get(&self, pager: &Pager, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_with(pager, key, <[u8]>::to_vec)
    }

    /// Whether `key` is present. Read-only.
    pub fn contains(&self, pager: &Pager, key: &[u8]) -> Result<bool> {
        Ok(self.get_with(pager, key, |_| ())?.is_some())
    }

    /// A cursor positioned at the first entry whose key is `>= key`. Read-only.
    pub fn cursor_ge(&self, pager: &Pager, key: &[u8]) -> Result<LeafCursor> {
        let Some((_, page)) = self.leaf_for(pager, key)? else {
            return Ok(LeafCursor::empty());
        };
        let (at, left, layout, next_leaf) = {
            let view = self.view(&page[..])?;
            let at = view.lower_bound(key)?;
            (at, view.len() - at.idx, view.layout, view.link())
        };
        Ok(LeafCursor {
            page: Some(page),
            layout,
            shape: self.shape,
            off: at.off,
            left,
            next_leaf,
            hops: 0,
        })
    }

    /// Walk the leaves holding the keys that start with `prefix`: for each,
    /// `on_leaf(view, from, to)` gets the run's slice of that leaf (entry
    /// `from` up to index `to`), found by two binary searches on a uniform
    /// leaf, so no key in the middle of the run is compared at all.
    fn for_each_run_leaf(
        &self,
        pager: &Pager,
        prefix: &[u8],
        mut on_leaf: impl FnMut(&NodeView<'_>, Pos, usize) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let upper = prefix_upper(prefix);
        let Some((_, mut page)) = self.leaf_for(pager, prefix)? else {
            return Ok(());
        };
        let mut first = true;
        let mut hops = 0u64;
        loop {
            let next = {
                let view = self.view(&page[..])?;
                if !view.is_leaf() {
                    return Err(corrupt("leaf chain reaches an internal node"));
                }
                let from = if first {
                    view.lower_bound(prefix)?
                } else {
                    Pos { idx: 0, off: 7 }
                };
                let to = match &upper {
                    // Past the first leaf of a long run most leaves lie
                    // wholly inside it: one comparison with the last key
                    // instead of a binary search.
                    Some(u) if !first && view.last_key_below(u)? == Some(true) => view.len(),
                    Some(u) => view.lower_bound(u)?.idx,
                    None => view.len(),
                };
                if from.idx < to && on_leaf(&view, from, to)?.is_break() {
                    return Ok(());
                }
                if to < view.len() || view.link() == 0 {
                    return Ok(());
                }
                view.link()
            };
            hops += 1;
            if hops > u64::from(pager.page_count()) {
                return Err(corrupt("cyclic leaf chain"));
            }
            page = pager.read_page_shared(next)?;
            first = false;
        }
    }

    /// Visit every entry whose key starts with `prefix`, in key order, without
    /// copying: `f(key, value)` sees slices of the cached page and may stop
    /// the scan by returning [`ControlFlow::Break`]. Read-only.
    pub fn scan_prefix_with(
        &self,
        pager: &Pager,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], &[u8]) -> ControlFlow<()>,
    ) -> Result<()> {
        self.for_each_run_leaf(pager, prefix, |view, from, to| {
            view.visit(from, to, &mut |k, v| f(k, v))
        })
    }

    /// Hand the keys from `from` (which is not before those that start with
    /// `prefix`) on that start with `prefix` to `f`, for a
    /// reader of many of them, of a tree of 12-byte keys without values: the
    /// pages are read ahead, and past the cache unless it `keeps` them there
    /// ([`Pager::read_passing`]). It ends with the leaf in which the `most`th key
    /// was handed out. Whether there may be more.
    ///
    /// `f` gets the entries of a leaf together, as they lie in the page: a key
    /// between the two bytes of its length and two of its value's. All of them
    /// were looked at before, and an odd one is an error. Read-only.
    pub(crate) fn pass_keys(
        &self,
        pager: &Pager,
        from: &[u8],
        prefix: &[u8],
        most: usize,
        keeps: bool,
        mut f: impl FnMut(&[[u8; 16]]),
    ) -> Result<bool> {
        const K: usize = 12;
        const STRIDE: usize = 2 + K + 2;
        let upper = prefix_upper(prefix);
        let mut pass = Passing::new(keeps);
        let mut next = self.root(pager);
        if next == 0 {
            return Ok(false);
        }
        let mut depth = 0;
        while let Some(child) = pager.read_passing(next, &mut pass, |page| {
            let view = self.view(page)?;
            if view.is_leaf() {
                return Ok(None);
            }
            view.child_for(from).map(Some)
        })? {
            depth += 1;
            if depth >= MAX_DEPTH {
                return Err(corrupt("tree deeper than the depth limit (a cycle?)"));
            }
            next = child;
        }
        let (mut seen, mut hops) = (0, 0u64);
        loop {
            let (n, link) = pager.read_passing(next, &mut pass, |page| {
                let view = self.view(page)?;
                if !view.is_leaf() {
                    return Err(corrupt("leaf chain reaches an internal node"));
                }
                let start = match hops {
                    0 => view.lower_bound(from)?,
                    _ => Pos {
                        idx: 0,
                        off: NODE_HEADER,
                    },
                };
                let to = match &upper {
                    Some(u) if view.last_key_below(u)? == Some(true) => view.len(),
                    Some(u) => view.lower_bound(u)?.idx,
                    None => view.len(),
                };
                let n = to.saturating_sub(start.idx);
                match view.layout {
                    Layout::Uniform {
                        klen: K, vlen: 0, ..
                    } => {
                        let run = &page[start.off..start.off + n * STRIDE];
                        let (entries, _) = run.as_chunks::<STRIDE>();
                        let odd = entries.iter().fold(0, |odd, e| {
                            let klen = u16::from_le_bytes([e[0], e[1]]);
                            let vlen = u16::from_le_bytes([e[STRIDE - 2], e[STRIDE - 1]]);
                            odd | (klen ^ K as u16) | vlen
                        });
                        if odd != 0 {
                            return Err(odd_entry());
                        }
                        f(entries);
                    }
                    _ if n == 0 => {}
                    _ => return Err(odd_entry()),
                }
                let ends = to < view.len() || view.link() == 0;
                Ok((n, (!ends).then_some(view.link())))
            })?;
            seen += n;
            let Some(link) = link else {
                return Ok(false);
            };
            if seen >= most {
                return Ok(true);
            }
            hops += 1;
            if hops > u64::from(pager.page_count()) {
                return Err(corrupt("cyclic leaf chain"));
            }
            next = link;
        }
    }

    /// Visit the entries whose key starts with `prefix` as runs of keys that
    /// share their first `LEN` bytes, in key order: `f(key, n)` for `n`
    /// entries that follow each other, `key` the first of them. A run comes
    /// in several pieces, one after the other, where it crosses a leaf (and,
    /// on a leaf whose entries vary in size, entry by entry): the caller adds
    /// up the pieces whose keys share the bytes. On a uniform leaf (every
    /// fixed-width tree) only a few entries of a long run are looked at. A key
    /// shorter than `LEN` is an error, as is an error `f` returns. Read-only.
    pub(crate) fn scan_runs_with<const LEN: usize>(
        &self,
        pager: &Pager,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], usize) -> Result<()>,
    ) -> Result<()> {
        let short = || corrupt("a key is shorter than the runs asked for");
        self.for_each_run_leaf(pager, prefix, |view, from, to| {
            if let Layout::Uniform { stride, klen, .. } = view.layout {
                if klen < LEN {
                    return Err(short());
                }
                let mut i = from.idx;
                while i < to {
                    let end = view.run_end::<LEN>(stride, klen, i, to)?;
                    f(view.ukey(stride, klen, i)?, end - i)?;
                    i = end;
                }
                return Ok(ControlFlow::Continue(()));
            }
            let mut failed = None;
            let flow = view.visit(from, to, &mut |k, _| match if k.len() < LEN {
                Err(short())
            } else {
                f(k, 1)
            } {
                Ok(()) => ControlFlow::Continue(()),
                Err(e) => {
                    failed = Some(e);
                    ControlFlow::Break(())
                }
            })?;
            failed.map_or(Ok(flow), Err)
        })
    }

    /// The first entry whose key starts with `prefix` (owned copies). Read-only.
    pub fn first_with_prefix(
        &self,
        pager: &Pager,
        prefix: &[u8],
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let mut first = None;
        self.scan_prefix_with(pager, prefix, |k, v| {
            first = Some((k.to_vec(), v.to_vec()));
            ControlFlow::Break(())
        })?;
        Ok(first)
    }

    /// All entries whose key starts with `prefix`, in key order, as owned
    /// copies. Read-only (`&Pager`) so it can run concurrently with other
    /// readers. Prefer [`scan_prefix_with`](Self::scan_prefix_with), which
    /// allocates nothing per entry; this materializing form parses whole
    /// `Node`s and is kept as the reference the zero-copy path is tested
    /// against.
    pub fn scan_prefix(&self, pager: &Pager, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let Some((mut page, mut idx)) = self.find_leaf_ge(pager, prefix)? else {
            return Ok(out);
        };
        loop {
            let node = read_node(pager, page)?;
            while idx < node.keys.len() {
                let k = &node.keys[idx];
                if k.starts_with(prefix) {
                    out.push((k.clone(), node.vals[idx].clone()));
                } else if k.as_slice() > prefix {
                    return Ok(out);
                }
                idx += 1;
            }
            if node.link == 0 {
                return Ok(out);
            }
            page = node.link;
            idx = 0;
        }
    }

    /// All entries in key order.
    pub fn iter_all(&self, pager: &Pager) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        self.scan_prefix_with(pager, &[], |k, v| {
            out.push((k.to_vec(), v.to_vec()));
            ControlFlow::Continue(())
        })?;
        Ok(out)
    }

    /// Number of entries whose key starts with `prefix`, without materializing
    /// keys/values. This is the degree-bounded counterpart of
    /// [`scan_prefix`](Self::scan_prefix): on uniform leaves (every fixed-width
    /// tree) it costs two binary searches per leaf of the run and touches no
    /// entry in between, so a "degree" query (e.g. how many objects a
    /// `(sub, pred)` has) costs `O(height + leaves)` and allocates nothing.
    /// Read-only.
    pub fn count_prefix(&self, pager: &Pager, prefix: &[u8]) -> Result<usize> {
        let mut n = 0usize;
        self.for_each_run_leaf(pager, prefix, |_, from, to| {
            n += to - from.idx;
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(n)
    }

    /// [`count_prefix`](Self::count_prefix) if it is at most `limit`, else
    /// `limit + 1`: the leaves after the one that takes the count past
    /// `limit` are not read. Read-only.
    pub(crate) fn count_prefix_within(
        &self,
        pager: &Pager,
        prefix: &[u8],
        limit: u64,
    ) -> Result<u64> {
        let mut n = 0u64;
        self.for_each_run_leaf(pager, prefix, |_, from, to| {
            n += (to - from.idx) as u64;
            Ok(if n > limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(n.min(limit.saturating_add(1)))
    }

    /// Whether *any* entry has a key starting with `prefix`. Descends to the first
    /// key `>= prefix` and checks it — `O(height)`, touching a single leaf (or
    /// its successor) — so it is far cheaper than a scan when the caller only
    /// needs a yes/no (e.g. maintaining a distinct-count on insert/delete).
    /// Read-only.
    pub fn prefix_exists(&self, pager: &Pager, prefix: &[u8]) -> Result<bool> {
        let mut found = false;
        self.for_each_run_leaf(pager, prefix, |_, _, _| {
            found = true;
            Ok(ControlFlow::Break(()))
        })?;
        Ok(found)
    }

    /// The leaf holding the first key `>= key` and that key's index in it.
    fn find_leaf_ge(&self, pager: &Pager, key: &[u8]) -> Result<Option<(PageId, usize)>> {
        let Some((id, page)) = self.leaf_for(pager, key)? else {
            return Ok(None);
        };
        let at = self.view(&page[..])?.lower_bound(key)?;
        Ok(Some((id, at.idx)))
    }

    // ---- deletion (gStore tree node merge / redistribution) ---------------

    /// Remove `key`. Returns `true` if it was present. Empty leaves and
    /// single-child internal nodes are merged away, shrinking the tree and
    /// returning freed pages to the pager's free list. The leaf-link chain and
    /// every separator stay consistent, so subsequent `get`/`scan_prefix` see a
    /// well-formed tree.
    pub fn delete(&self, pager: &mut Pager, key: &[u8]) -> Result<bool> {
        let root = self.root(pager);
        if root == 0 {
            return Ok(false);
        }
        if self.delete_rec(pager, root, 0, key)?.is_none() {
            return Ok(false);
        }
        // Shrink the root: an empty leaf clears the tree; an internal node that
        // lost its last separator is replaced by its sole remaining child.
        let left = {
            let shared = pager.read_page_shared(root)?;
            let view = self.view(&shared[..])?;
            match (view.is_empty(), view.is_leaf()) {
                (false, _) => root,
                (true, true) => 0,
                (true, false) => view.link(),
            }
        };
        if left != root {
            pager.free(root)?;
            self.set_root(pager, left);
        }
        Ok(true)
    }

    /// Remove `key` from the subtree at `page`, `depth` levels below the root.
    /// `None` when the subtree does not hold it (nothing is written), else
    /// whether the node at `page` is underfull now ([`UNDERFLOW_BYTES`]), which
    /// is for the caller, its parent, to repair. The leaf is changed in place;
    /// nodes are parsed only for a repair.
    fn delete_rec(
        &self,
        pager: &mut Pager,
        page: PageId,
        depth: usize,
        key: &[u8],
    ) -> Result<Option<bool>> {
        check_depth(depth)?;
        let shared = pager.read_page_shared(page)?;
        if is_leaf_page(&shared) {
            let slot = self.leaf_to_write(&shared)?.slot(key)?;
            if !slot.occupied() {
                return Ok(None);
            }
            edit_leaf(pager, page, shared, slot, None)?;
            return Ok(Some(slot.used_with(0) < UNDERFLOW_BYTES));
        }
        let view = self.view(&shared[..])?;
        let (ci, child) = view.child_at(key)?;
        let Some(child_underfull) = self.delete_rec(pager, child, depth + 1, key)? else {
            return Ok(None);
        };
        if !child_underfull {
            // This node did not change, but it may have been underfull before
            // (a bulk-built tree's last nodes, a repair that was not
            // possible): the parent tries again whenever a delete comes by.
            return Ok(Some(view.used()? < UNDERFLOW_BYTES));
        }
        let left = match self.borrow_leaf_entry(pager, page, &shared, ci)? {
            Some(left) => left,
            None => {
                let mut node = Node::parse(&shared)?;
                drop(shared);
                self.rebalance(pager, &mut node, page, ci)?;
                node.size()
            }
        };
        Ok(Some(left < UNDERFLOW_BYTES))
    }

    /// Repair the underfull leaf `ci` of the node `parent` (page `parent_page`)
    /// with one entry of a sibling that can spare it: the left one's last, else the
    /// right one's first. The three pages are changed in place. Returns the size
    /// of the parent after that; `None`, nothing written, when there is no such
    /// sibling or the children are not leaves.
    fn borrow_leaf_entry(
        &self,
        pager: &mut Pager,
        parent_page: PageId,
        parent: &Page,
        ci: usize,
    ) -> Result<Option<usize>> {
        let node = NodeView::new(parent)?;
        let child_id = node.child(ci)?;
        let child = pager.read_page_shared(child_id)?;
        if !is_leaf_page(&child) {
            return Ok(None);
        }
        let child_view = self.leaf_to_write(&child)?;
        let (child_used, node_used) = (child_view.used()?, node.used()?);
        for from_left in [true, false] {
            // The separator between the two leaves, and the sibling.
            let sep = if from_left { ci.wrapping_sub(1) } else { ci };
            if sep >= node.len() {
                continue;
            }
            let sibling_id = node.child(if from_left { sep } else { ci + 1 })?;
            let sibling = pager.read_page_shared(sibling_id)?;
            if !is_leaf_page(&sibling) || sibling_id == child_id {
                return Err(corrupt("a node's children are not siblings"));
            }
            let view = self.leaf_to_write(&sibling)?;
            if view.len() < 2 {
                continue;
            }
            let entry = view.entry(if from_left { view.len() - 1 } else { 0 })?;
            // The separator becomes the first key of the right one of the two:
            // the entry that moves right, or the one behind that which moves left.
            // A key is stored alike in leaves and inner nodes.
            let first = if from_left { entry.start } else { entry.end };
            let key = slice_at(&sibling[..], first, 2 + read_u16_at(&sibling[..], first)?)?;
            let sep = node.entry(sep)?;
            let sep = sep.start..sep.end - 4;
            let (view_used, node_after) = (view.used()?, node_used - sep.len() + key.len());
            if view_used - entry.len() < UNDERFLOW_BYTES
                || child_used + entry.len() > PAGE_SIZE
                || node_after > PAGE_SIZE
            {
                continue;
            }
            let (mut node_page, mut child_page, mut sibling_page) = (*parent, *child, *sibling);
            splice(&mut node_page, sep, node_used, &[key]);
            let to = if from_left { NODE_HEADER } else { child_used };
            let moved = &sibling[entry.clone()];
            splice(&mut child_page, to..to, child_used, &[moved]);
            set_leaf_len(&mut child_page, child_view.len() + 1);
            splice(&mut sibling_page, entry, view_used, &[]);
            set_leaf_len(&mut sibling_page, view.len() - 1);
            drop((child, sibling));
            pager.write_page(sibling_id, &sibling_page)?;
            pager.write_page(child_id, &child_page)?;
            pager.write_page(parent_page, &node_page)?;
            return Ok(Some(node_after));
        }
        Ok(None)
    }

    /// Repair an underfull child at index `ci` (in the parent's full child
    /// vector): an inner node borrows one entry from a sibling that can spare
    /// it, else it is merged with one. A leaf is only merged: its caller tried
    /// [`borrow_leaf_entry`](Self::borrow_leaf_entry) first. The parent is
    /// mutated in place and written back here; sibling/child pages are
    /// rewritten and any emptied page is freed.
    /// Projected sizes are checked exactly so a node never overflows its page.
    fn rebalance(
        &self,
        pager: &mut Pager,
        parent: &mut Node,
        parent_page: PageId,
        ci: usize,
    ) -> Result<()> {
        let all = parent.children_vec();
        let mut child = (all[ci], read_node(pager, all[ci])?);
        let is_leaf = child.1.is_leaf;
        // Whether `sibling` can give its entry `i` to the child: the entry's
        // key moves up to the separator `sep`, which moves down.
        let can_give = |sibling: &Node, i: usize, sep: usize| {
            let (key, sep) = (sibling.keys[i].len(), parent.keys[sep].len());
            sibling.size() - (6 + key) >= UNDERFLOW_BYTES
                && child.1.size() + 6 + sep <= PAGE_SIZE
                && parent.size() - sep + key <= PAGE_SIZE
        };

        // Borrow from the left sibling.
        let mut left = None;
        if ci > 0 {
            let (id, sibling) = left.insert(read_sibling(pager, all[ci - 1], &child)?);
            let n = sibling.keys.len();
            if !is_leaf && n >= 2 && can_give(sibling, n - 1, ci - 1) {
                let (key, moved) = (sibling.keys.remove(n - 1), sibling.children.remove(n - 1));
                let sep = std::mem::replace(&mut parent.keys[ci - 1], key);
                // The separator comes down in front of the child's old
                // leftmost child.
                let first = std::mem::replace(&mut child.1.link, moved);
                child.1.keys.insert(0, sep);
                child.1.children.insert(0, first);
                write_node(pager, *id, sibling)?;
                write_node(pager, child.0, &child.1)?;
                return write_node(pager, parent_page, parent);
            }
        }
        // Borrow from the right sibling.
        let mut right = None;
        if ci + 1 < all.len() {
            let (id, sibling) = right.insert(read_sibling(pager, all[ci + 1], &child)?);
            if !is_leaf && sibling.keys.len() >= 2 && can_give(sibling, 0, ci) {
                let (key, next) = (sibling.keys.remove(0), sibling.children.remove(0));
                let sep = std::mem::replace(&mut parent.keys[ci], key);
                child.1.keys.push(sep);
                child
                    .1
                    .children
                    .push(std::mem::replace(&mut sibling.link, next));
                write_node(pager, child.0, &child.1)?;
                write_node(pager, *id, sibling)?;
                return write_node(pager, parent_page, parent);
            }
        }
        // Merge with the left sibling, else merge the right sibling into the
        // child: the right one of the two goes into the other, and its page and
        // the separator `sep` between them go away.
        let fits = |a: &Node, b: &Node, sep: usize| {
            let comes_down = if is_leaf {
                0
            } else {
                6 + parent.keys[sep].len()
            };
            a.size() + b.size() - NODE_HEADER + comes_down <= PAGE_SIZE
        };
        let (sep, mut into, from) = match (left, right) {
            (Some(left), _) if fits(&left.1, &child.1, ci - 1) => (ci - 1, left, child),
            (_, Some(right)) if fits(&child.1, &right.1, ci) => (ci, child, right),
            // No feasible rebalance (e.g. lone huge entries): leave the node
            // underfull. The tree stays correct, only slightly less compact.
            _ => return Ok(()),
        };
        let sep_key = parent.keys.remove(sep);
        parent.children.remove(sep);
        into.1.absorb(sep_key, from.1);
        write_node(pager, into.0, &into.1)?;
        pager.free(from.0)?;
        write_node(pager, parent_page, parent)
    }
}

/// Parse the node on page `id`.
fn read_node(pager: &Pager, id: PageId) -> Result<Node> {
    Node::parse(&*pager.read_page_shared(id)?)
}

/// Parse a node next to `child` under the same parent. One of the other kind
/// (a leaf beside an internal node), or the same page again, is a damaged tree.
fn read_sibling(pager: &Pager, id: PageId, child: &(PageId, Node)) -> Result<(PageId, Node)> {
    let node = read_node(pager, id)?;
    if id == child.0 || node.is_leaf != child.1.is_leaf {
        return Err(corrupt("a node's children are not siblings"));
    }
    Ok((id, node))
}

/// Whether a node page is a leaf's.
fn is_leaf_page(page: &Page) -> bool {
    page[0] != 0
}

/// Refuse a descent that has passed [`MAX_DEPTH`] levels.
fn check_depth(depth: usize) -> Result<()> {
    if depth < MAX_DEPTH {
        Ok(())
    } else {
        Err(corrupt("tree deeper than the depth limit (a cycle?)"))
    }
}

/// Write the leaf `id`, whose bytes are `shared`, with `entry` (or nothing) in
/// `slot` (see [`splice_entry`]). Takes the shared page so that the cache's
/// copy has no other holder by the time it is written: `write_page` then
/// overwrites it instead of allocating a new one.
fn edit_leaf(
    pager: &mut Pager,
    id: PageId,
    shared: Arc<Page>,
    slot: Slot,
    entry: Option<(&[u8], &[u8])>,
) -> Result<()> {
    let mut page: Page = *shared;
    drop(shared);
    splice_entry(&mut page, slot, entry);
    pager.write_page(id, &page)
}

/// Write `node` to page `id`. A node larger than a page is an error, never a
/// write past the page buffer (the splits and rebalances size every node they
/// write, so this is a backstop).
fn write_node(pager: &mut Pager, id: PageId, node: &Node) -> Result<()> {
    let size = node.size();
    if size > PAGE_SIZE {
        return Err(GStoreError::Serialize(format!(
            "B+ tree node of {size} bytes does not fit a {PAGE_SIZE}-byte page"
        )));
    }
    pager.write_page(id, &node.serialize())
}

/// `[0, s0, s0+s1, …]`: the running byte totals of `sizes`.
fn prefix_sums(sizes: &[usize]) -> Vec<usize> {
    let mut sums = Vec::with_capacity(sizes.len() + 1);
    sums.push(0);
    for s in sizes {
        sums.push(sums[sums.len() - 1] + s);
    }
    sums
}

/// Where to cut an overflowing leaf whose entries take `sizes` bytes: the
/// index of each new right sibling's first entry. The middle entry when both
/// halves fit a page (the classic split, so trees of small entries are laid
/// out as before); else the two-way cut with the most even halves; else the
/// fewest pages, packed greedily from the left. A leaf that fitted a page
/// before one entry was added or grown always splits in at most three (its
/// old entries before and after that entry, and the entry itself). `None`
/// only if a single entry exceeds a page.
fn leaf_cuts(sizes: &[usize]) -> Option<Vec<usize>> {
    let n = sizes.len();
    let sums = prefix_sums(sizes);
    let fits = |a: usize, b: usize| sums[b] - sums[a] <= NODE_ROOM;
    if n >= 2 && fits(0, n / 2) && fits(n / 2, n) {
        return Some(vec![n / 2]);
    }
    let even = (1..n)
        .filter(|&j| fits(0, j) && fits(j, n))
        .min_by_key(|&j| sums[j].abs_diff(sums[n] - sums[j]));
    if let Some(j) = even {
        return Some(vec![j]);
    }
    let mut cuts = Vec::new();
    let mut start = 0;
    while start < n {
        let mut end = start;
        while end < n && fits(start, end + 1) {
            end += 1;
        }
        if end == start {
            return None;
        }
        if end < n {
            cuts.push(end);
        }
        start = end;
    }
    Some(cuts)
}

/// Which separator of an overflowing internal node (entries of `sizes` bytes)
/// moves up in a split, leaving both halves non-empty and within a page: the
/// middle one when that works (the classic split), else the one with the most
/// even halves. With every separator within half a node ([`MAX_KEY_LEN`]) one
/// always exists: the node fitted a page before at most two new separators
/// arrived, so the entries total at most two pages, and the separator at the
/// byte midpoint (or its neighbour, when the midpoint falls on the first or
/// last) leaves at most one page on each side. `None` otherwise.
fn internal_cut(sizes: &[usize]) -> Option<usize> {
    let n = sizes.len();
    let sums = prefix_sums(sizes);
    let ok = |m: usize| {
        m >= 1 && m + 1 < n && sums[m] <= NODE_ROOM && sums[n] - sums[m + 1] <= NODE_ROOM
    };
    if ok(n / 2) {
        return Some(n / 2);
    }
    (1..n.saturating_sub(1))
        .filter(|&m| ok(m))
        .min_by_key(|&m| sums[m].abs_diff(sums[n] - sums[m + 1]))
}

/// Serialized byte size of the entry at index `i` (a key+value for a leaf, or a
/// separator key + one child pointer for an internal node) — used to project a
/// node's size before borrowing.
fn boundary_bytes(node: &Node, i: usize) -> usize {
    if node.is_leaf {
        2 + node.keys[i].len() + 2 + node.vals[i].len()
    } else {
        2 + node.keys[i].len() + 4
    }
}

/// Encode a `u32` big-endian (byte order == numeric order, for range scans).
pub fn be32(x: u32) -> [u8; 4] {
    x.to_be_bytes()
}

/// Decode a 4-byte big-endian slice to `u32`.
pub fn de32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap())
}

#[cfg(test)]
mod write_tests;

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Nodes parsed by this thread (`Node::parse`): the work an in-place
        /// write spares.
        pub(super) static NODES_PARSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("gstore_bt_{tag}_{}.kv", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(p.with_extension("kv.wal"));
        p
    }

    #[test]
    fn insert_get_basic() {
        let path = tmp("basic");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        t.insert(&mut pg, b"alice", b"1").unwrap();
        t.insert(&mut pg, b"bob", b"2").unwrap();
        t.insert(&mut pg, b"carol", b"3").unwrap();
        assert_eq!(t.get(&pg, b"bob").unwrap().as_deref(), Some(&b"2"[..]));
        assert_eq!(t.get(&pg, b"alice").unwrap().as_deref(), Some(&b"1"[..]));
        assert_eq!(t.get(&pg, b"dave").unwrap(), None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn count_and_exists_prefix_match_scan() {
        // count_prefix / prefix_exists must agree with a full scan_prefix over
        // composite (a, b, c) keys, including empty and absent prefixes.
        let path = tmp("count_exists");
        let mut pg = Pager::open(&path, 128).unwrap();
        let t = BTree::new(0);
        // (a, b, c): a in {1,2}, b in 0..3, c in 0..4 → 2*3*4 = 24 keys.
        for a in 1u32..=2 {
            for b in 0u32..3 {
                for c in 0u32..4 {
                    let mut k = [0u8; 12];
                    k[0..4].copy_from_slice(&be32(a));
                    k[4..8].copy_from_slice(&be32(b));
                    k[8..12].copy_from_slice(&be32(c));
                    t.insert(&mut pg, &k, b"").unwrap();
                }
            }
        }
        let count_via_scan = |prefix: &[u8]| t.scan_prefix(&pg, prefix).unwrap().len();
        for prefix in [
            &[][..],
            &be32(1)[..], // a = 1  → 12
            &be32(2)[..], // a = 2  → 12
            &be32(3)[..], // absent → 0
            &{
                let mut p = [0u8; 8];
                p[0..4].copy_from_slice(&be32(1));
                p[4..8].copy_from_slice(&be32(2));
                p
            }[..], // (1,2) → 4
        ] {
            assert_eq!(
                t.count_prefix(&pg, prefix).unwrap(),
                count_via_scan(prefix),
                "count_prefix disagrees for {prefix:?}"
            );
            assert_eq!(
                t.prefix_exists(&pg, prefix).unwrap(),
                count_via_scan(prefix) > 0,
                "prefix_exists disagrees for {prefix:?}"
            );
        }
        assert_eq!(t.count_prefix(&pg, &[]).unwrap(), 24);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn count_and_exists_track_deletes_across_splits() {
        // After enough inserts to split, and after deleting a whole prefix group,
        // count_prefix / prefix_exists stay exact.
        let path = tmp("count_delete");
        let mut pg = Pager::open(&path, 128).unwrap();
        let t = BTree::new(0);
        let n = 2000u32;
        for i in 0..n {
            // group = i / 100, so 20 groups of 100, keyed (group, i).
            let mut k = [0u8; 8];
            k[0..4].copy_from_slice(&be32(i / 100));
            k[4..8].copy_from_slice(&be32(i));
            t.insert(&mut pg, &k, b"").unwrap();
        }
        assert_eq!(t.count_prefix(&pg, &be32(5)).unwrap(), 100);
        assert!(t.prefix_exists(&pg, &be32(5)).unwrap());
        // Delete group 5 entirely.
        for i in 500..600u32 {
            let mut k = [0u8; 8];
            k[0..4].copy_from_slice(&be32(5));
            k[4..8].copy_from_slice(&be32(i));
            assert!(t.delete(&mut pg, &k).unwrap());
        }
        assert_eq!(t.count_prefix(&pg, &be32(5)).unwrap(), 0);
        assert!(!t.prefix_exists(&pg, &be32(5)).unwrap());
        // A neighbouring group is untouched.
        assert_eq!(t.count_prefix(&pg, &be32(6)).unwrap(), 100);
        assert!(t.prefix_exists(&pg, &be32(6)).unwrap());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn replace_value() {
        let path = tmp("replace");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        t.insert(&mut pg, b"k", b"1").unwrap();
        t.insert(&mut pg, b"k", b"99").unwrap();
        assert_eq!(t.get(&pg, b"k").unwrap().as_deref(), Some(&b"99"[..]));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn many_inserts_force_splits_and_stay_correct() {
        let path = tmp("splits");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let n = 5000u32;
        for i in 0..n {
            t.insert(&mut pg, format!("key{i:08}").as_bytes(), &be32(i))
                .unwrap();
        }
        for i in 0..n {
            assert_eq!(
                t.get(&pg, format!("key{i:08}").as_bytes()).unwrap(),
                Some(be32(i).to_vec()),
                "key {i}"
            );
        }
        assert!(pg.page_count() > 2, "expected splits to allocate pages");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn prefix_scan() {
        let path = tmp("prefix");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let key = |s: u32, p: u32, o: u32| {
            let mut k = Vec::with_capacity(12);
            k.extend_from_slice(&be32(s));
            k.extend_from_slice(&be32(p));
            k.extend_from_slice(&be32(o));
            k
        };
        t.insert(&mut pg, &key(1, 10, 100), b"").unwrap();
        t.insert(&mut pg, &key(1, 10, 200), b"").unwrap();
        t.insert(&mut pg, &key(1, 20, 300), b"").unwrap();
        t.insert(&mut pg, &key(2, 10, 100), b"").unwrap();

        let mut p = Vec::new();
        p.extend_from_slice(&be32(1));
        assert_eq!(t.scan_prefix(&pg, &p).unwrap().len(), 3);

        let mut p2 = Vec::new();
        p2.extend_from_slice(&be32(1));
        p2.extend_from_slice(&be32(10));
        assert_eq!(t.scan_prefix(&pg, &p2).unwrap().len(), 2);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn persists_across_reopen() {
        let path = tmp("persist");
        {
            let mut pg = Pager::open(&path, 64).unwrap();
            let t = BTree::new(0);
            for i in 0..1000u32 {
                t.insert(&mut pg, format!("k{i:05}").as_bytes(), &be32(i))
                    .unwrap();
            }
            pg.flush().unwrap();
        }
        {
            let pg = Pager::open(&path, 64).unwrap();
            let t = BTree::new(0);
            assert_eq!(t.get(&pg, b"k00500").unwrap(), Some(be32(500).to_vec()));
            assert_eq!(t.iter_all(&pg).unwrap().len(), 1000);
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_basic_and_missing() {
        let path = tmp("del_basic");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        t.insert(&mut pg, b"a", b"1").unwrap();
        t.insert(&mut pg, b"b", b"2").unwrap();
        t.insert(&mut pg, b"c", b"3").unwrap();
        assert!(t.delete(&mut pg, b"b").unwrap());
        assert_eq!(t.get(&pg, b"b").unwrap(), None);
        assert_eq!(t.get(&pg, b"a").unwrap().as_deref(), Some(&b"1"[..]));
        assert_eq!(t.get(&pg, b"c").unwrap().as_deref(), Some(&b"3"[..]));
        // deleting an absent key is a no-op false
        assert!(!t.delete(&mut pg, b"zz").unwrap());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_all_clears_tree_and_frees_pages() {
        let path = tmp("del_all");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let n = 2000u32;
        for i in 0..n {
            t.insert(&mut pg, format!("key{i:08}").as_bytes(), &be32(i))
                .unwrap();
        }
        let peak = pg.page_count();
        for i in 0..n {
            assert!(
                t.delete(&mut pg, format!("key{i:08}").as_bytes()).unwrap(),
                "delete {i}"
            );
        }
        // every key is gone and the tree is empty
        for i in 0..n {
            assert_eq!(t.get(&pg, format!("key{i:08}").as_bytes()).unwrap(), None);
        }
        assert!(t.iter_all(&pg).unwrap().is_empty());
        assert_eq!(t.root(&pg), 0, "root reset after deleting everything");
        // re-inserting reuses freed pages rather than growing unbounded
        for i in 0..n {
            t.insert(&mut pg, format!("key{i:08}").as_bytes(), &be32(i))
                .unwrap();
        }
        assert!(
            pg.page_count() <= peak + 1,
            "freed pages should be reused on re-insert (peak {peak}, now {})",
            pg.page_count()
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_half_keeps_other_half_correct() {
        let path = tmp("del_half");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let n = 3000u32;
        for i in 0..n {
            t.insert(&mut pg, format!("k{i:08}").as_bytes(), &be32(i))
                .unwrap();
        }
        // delete every even key
        for i in (0..n).step_by(2) {
            assert!(t.delete(&mut pg, format!("k{i:08}").as_bytes()).unwrap());
        }
        for i in 0..n {
            let got = t.get(&pg, format!("k{i:08}").as_bytes()).unwrap();
            if i % 2 == 0 {
                assert_eq!(got, None, "even key {i} should be gone");
            } else {
                assert_eq!(got, Some(be32(i).to_vec()), "odd key {i} survives");
            }
        }
        // surviving keys are exactly the odd ones, and the leaf chain is intact
        let all = t.iter_all(&pg).unwrap();
        assert_eq!(all.len() as u32, n / 2);
        // ordered + ascending (leaf links consistent after merges)
        assert!(all.windows(2).all(|w| w[0].0 < w[1].0));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn delete_then_reinsert_persists() {
        let path = tmp("del_persist");
        {
            let mut pg = Pager::open(&path, 64).unwrap();
            let t = BTree::new(0);
            for i in 0..1500u32 {
                t.insert(&mut pg, format!("k{i:06}").as_bytes(), &be32(i))
                    .unwrap();
            }
            for i in 500..1000u32 {
                t.delete(&mut pg, format!("k{i:06}").as_bytes()).unwrap();
            }
            pg.flush().unwrap();
        }
        {
            let pg = Pager::open(&path, 64).unwrap();
            let t = BTree::new(0);
            assert_eq!(t.get(&pg, b"k000400").unwrap(), Some(be32(400).to_vec()));
            assert_eq!(t.get(&pg, b"k000700").unwrap(), None);
            assert_eq!(t.get(&pg, b"k001200").unwrap(), Some(be32(1200).to_vec()));
            assert_eq!(t.iter_all(&pg).unwrap().len(), 1000);
        }
        std::fs::remove_file(&path).ok();
    }

    // ---- Phase 6 R1-KV: zero-copy NodeView reads ---------------------------

    /// xorshift64*: a tiny deterministic generator for the property tests.
    pub(super) struct Rng(pub(super) u64);
    impl Rng {
        pub(super) fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        pub(super) fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
        pub(super) fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    /// A random well-formed node (sorted distinct keys) that fits a page.
    pub(super) fn random_node(rng: &mut Rng) -> Node {
        let is_leaf = rng.below(2) == 0;
        let mut keys: Vec<Vec<u8>> = (0..rng.below(120))
            .map(|_| {
                let n = rng.below(24);
                rng.bytes(n)
            })
            .collect();
        keys.sort();
        keys.dedup();
        let mut node = Node {
            is_leaf,
            link: rng.next() as u32,
            keys: Vec::new(),
            vals: Vec::new(),
            children: Vec::new(),
        };
        for k in keys {
            node.keys.push(k);
            if is_leaf {
                let n = rng.below(16);
                node.vals.push(rng.bytes(n));
            } else {
                node.children.push(rng.next() as u32);
            }
            if node.size() > PAGE_SIZE {
                node.keys.pop();
                node.vals.pop();
                node.children.pop();
                break;
            }
        }
        node
    }

    /// Every entry of `view`, decoded (`Err` if any entry is malformed).
    #[allow(clippy::type_complexity)]
    fn view_entries(view: &NodeView) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<PageId>)> {
        let (mut ks, mut vs, mut cs) = (Vec::new(), Vec::new(), Vec::new());
        let mut it = view.entries();
        if view.is_leaf() {
            while let Some((k, v)) = it.next_kv()? {
                ks.push(k.to_vec());
                vs.push(v.to_vec());
            }
        } else {
            while let Some((k, c)) = it.next_child()? {
                ks.push(k.to_vec());
                cs.push(c);
            }
        }
        Ok((ks, vs, cs))
    }

    #[test]
    fn node_view_matches_node_parse_on_random_pages() {
        let mut rng = Rng(0x5EED_1234_ABCD_0001);
        for round in 0..400 {
            // A valid page: the view decodes exactly what Node::parse does.
            let node = random_node(&mut rng);
            let page = node.serialize();
            let view = NodeView::new(&page).unwrap();
            let parsed = Node::parse(&page).unwrap();
            assert_eq!(view.is_leaf(), parsed.is_leaf, "round {round}");
            assert_eq!(view.link(), parsed.link);
            assert_eq!(view.len(), parsed.keys.len());
            let (ks, vs, cs) = view_entries(&view).unwrap();
            assert_eq!(ks, parsed.keys);
            assert_eq!(vs, parsed.vals);
            assert_eq!(cs, parsed.children);
            if !view.is_leaf() {
                // child_for agrees with the Node routing for random probes.
                for _ in 0..8 {
                    let n = rng.below(24);
                    let probe = rng.bytes(n);
                    let i = parsed.keys.partition_point(|k| k.as_slice() <= &probe[..]);
                    assert_eq!(view.child_for(&probe).unwrap(), parsed.children_vec()[i]);
                }
            }

            // A corrupted copy (random count / length bytes) and a page of pure
            // noise: the view never panics; when it decodes every entry, the
            // page is in bounds and Node::parse agrees.
            let mut bad = page;
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(64.min(PAGE_SIZE));
                bad[at] = rng.next() as u8;
            }
            let noise: Page = {
                let mut p = [0u8; PAGE_SIZE];
                for b in p.iter_mut() {
                    *b = rng.next() as u8;
                }
                p
            };
            for candidate in [&bad, &noise] {
                let view = NodeView::new(&candidate[..]).unwrap();
                if let Ok((ks, vs, cs)) = view_entries(&view) {
                    let parsed = Node::parse(candidate).unwrap();
                    assert_eq!((ks, vs, cs), (parsed.keys, parsed.vals, parsed.children));
                } else {
                    assert!(Node::parse(candidate).is_err());
                }
            }
        }
        assert!(NodeView::new(&[1, 0, 0]).is_err(), "short page");
    }

    /// A tree of `n` random composite keys (`a|b|c`, small id spaces).
    fn random_tree(pg: &mut Pager, rng: &mut Rng, n: usize) -> BTree {
        let t = BTree::new(0);
        for _ in 0..n {
            let mut k = Vec::with_capacity(12);
            k.extend_from_slice(&be32(rng.below(40) as u32));
            k.extend_from_slice(&be32(rng.below(8) as u32));
            k.extend_from_slice(&be32(rng.below(500) as u32));
            let n = rng.below(6);
            let v = rng.bytes(n);
            t.insert(pg, &k, &v).unwrap();
        }
        t
    }

    #[test]
    fn scan_prefix_with_equals_scan_prefix() {
        let path = tmp("scan_with");
        let mut pg = Pager::open(&path, 32).unwrap();
        let mut rng = Rng(42);
        let t = random_tree(&mut pg, &mut rng, 6000);
        // Delete a third so merged/borrowed leaves are part of the walk.
        for (k, _) in t.iter_all(&pg).unwrap().into_iter().step_by(3) {
            assert!(t.delete(&mut pg, &k).unwrap());
        }
        let mut prefixes: Vec<Vec<u8>> = vec![Vec::new(), vec![0xff; 5]];
        for _ in 0..300 {
            let a = rng.below(42) as u32;
            let mut p = be32(a).to_vec();
            match rng.below(4) {
                0 => {}
                1 => p.extend_from_slice(&be32(rng.below(9) as u32)),
                2 => p.truncate(1 + rng.below(3)),
                _ => {
                    p.extend_from_slice(&be32(rng.below(9) as u32));
                    p.extend_from_slice(&be32(rng.below(510) as u32));
                }
            }
            prefixes.push(p);
        }
        for p in &prefixes {
            let want = t.scan_prefix(&pg, p).unwrap();
            let mut got = Vec::new();
            t.scan_prefix_with(&pg, p, |k, v| {
                got.push((k.to_vec(), v.to_vec()));
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(got, want, "prefix {p:?}");
            assert_eq!(t.count_prefix(&pg, p).unwrap(), want.len());
            assert_eq!(t.prefix_exists(&pg, p).unwrap(), !want.is_empty());
            assert_eq!(t.first_with_prefix(&pg, p).unwrap(), want.first().cloned());
            // Early stop after two entries.
            let mut seen = 0;
            t.scan_prefix_with(&pg, p, |_, _| {
                seen += 1;
                if seen == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap();
            assert_eq!(seen, want.len().min(2));
            if p.len() == 12 {
                let hit = want.first().map(|(_, v)| v.clone());
                assert_eq!(t.get(&pg, p).unwrap(), hit);
                assert_eq!(t.contains(&pg, p).unwrap(), !want.is_empty());
                assert_eq!(
                    t.get_with(&pg, p, |v| v.len()).unwrap(),
                    want.first().map(|e| e.1.len())
                );
            }
        }
        // The cursor walks the whole tree in order.
        let all = t.scan_prefix(&pg, &[]).unwrap();
        let mut cur = t.cursor_ge(&pg, &[]).unwrap();
        let mut walked = Vec::new();
        while let Some((k, v)) = cur.next_entry(&pg).unwrap() {
            walked.push((k.to_vec(), v.to_vec()));
        }
        assert_eq!(walked, all);
        std::fs::remove_file(&path).ok();
    }

    /// Passes over a prefix, each from the key behind the last one of the pass
    /// before, hand out the keys of a plain scan, in runs that end with a leaf,
    /// whatever is in the cache; and from any key on. Entries of another size,
    /// a damaged page and a chain of leaves that does not end are errors.
    #[test]
    fn passes_give_the_keys_of_a_scan() {
        let path = tmp("pass_keys");
        let _files = Rm(path.clone());
        let mut pg = Pager::open(&path, 32).unwrap();
        let mut rng = Rng(5);
        let t = BTree::with_fixed_shape(0, 12, 0);
        let pass = |pg: &Pager, from: &[u8], prefix: &[u8], most| {
            let mut got: Vec<Vec<u8>> = Vec::new();
            // (With every other number at a time the pages are to stay in the cache.)
            let more = t.pass_keys(pg, from, prefix, most, most % 200 == 100, |entries| {
                got.extend(entries.iter().map(|e| e[2..14].to_vec()));
            });
            more.map(|more| (got, more))
        };
        assert_eq!(pass(&pg, &[], &[], 9).unwrap(), (vec![], false));
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for a in 0..5u32 {
            // (None of 1, and a few of 3.)
            for _ in 0..[4000, 0, 9000, 3, 700][a as usize] {
                keys.push(
                    [
                        be32(a),
                        be32(rng.below(300) as u32),
                        be32(rng.next() as u32),
                    ]
                    .concat(),
                );
            }
        }
        for k in &keys {
            t.insert(&mut pg, k, &[]).unwrap();
        }
        // Whole leaves empty out, and some more keys here and there.
        keys.sort();
        for (i, k) in keys.iter().enumerate() {
            if (6000..8000).contains(&i) || i % 7 == 0 {
                assert!(t.delete(&mut pg, k).unwrap());
            }
        }
        for on_disk in [false, true] {
            if on_disk {
                pg.flush().unwrap();
                pg = Pager::open(&path, 32).unwrap();
            }
            for prefix in [
                vec![],
                be32(1).to_vec(),
                be32(2).to_vec(),
                be32(3).to_vec(),
                be32(4).to_vec(),
                be32(9).to_vec(),
            ] {
                let all = t.scan_prefix(&pg, &prefix).unwrap();
                let want: Vec<Vec<u8>> = all.into_iter().map(|(k, _)| k).collect();
                for most in [1, 100, 1000, usize::MAX] {
                    let (mut got, mut from) = (Vec::new(), prefix.clone());
                    loop {
                        let (keys, more) = pass(&pg, &from, &prefix, most).unwrap();
                        assert!(!more || keys.len() >= most && keys.len() - most < 256);
                        got.extend(keys);
                        if !more {
                            break;
                        }
                        from = got.last().unwrap().clone();
                        from.push(0);
                    }
                    assert!(got == want, "{prefix:?}, {most} at a time");
                }
                for _ in 0..20 {
                    if !be32(2).starts_with(&prefix) {
                        break;
                    }
                    let from = [be32(2), be32(rng.below(310) as u32), be32(0)].concat();
                    let (got, _) = pass(&pg, &from, &prefix, usize::MAX).unwrap();
                    let at = want.partition_point(|k| *k < from);
                    assert!(got == want[at..], "{prefix:?} from {from:?}");
                }
            }
        }
        // Damage to a leaf: an entry in its middle, its kind, its link.
        let mut leaf = t.root(&pg);
        while let Some(child) = {
            let page = pg.read_page(leaf).unwrap();
            let view = t.view(&page).unwrap();
            (!view.is_leaf()).then(|| view.child_for(&be32(2)).unwrap())
        } {
            leaf = child;
        }
        let sound = pg.read_page(leaf).unwrap();
        let whole = |pg: &Pager| pass(pg, &[], &[], usize::MAX).map(|(keys, _)| keys.len());
        let n = whole(&pg).unwrap();
        for (at, byte) in [(7 + 16 * 5, 11), (7 + 16 * 5 + 14, 1), (0, 0)] {
            let mut page = sound;
            page[at] = byte;
            pg.write_page(leaf, &page).unwrap();
            assert!(whole(&pg).is_err(), "byte {at}");
        }
        let mut page = sound;
        page[1..5].copy_from_slice(&leaf.to_le_bytes());
        pg.write_page(leaf, &page).unwrap();
        assert!(whole(&pg).unwrap_err().to_string().contains("cyclic"));
        pg.write_page(leaf, &sound).unwrap();
        assert_eq!(whole(&pg).unwrap(), n);
        // Keys of another length, and values.
        for (len, value) in [(11, &[][..]), (12, &[1])] {
            let other = BTree::new(1);
            pg.set_root(1, 0);
            other.insert(&mut pg, &vec![1; len], value).unwrap();
            let read = other.pass_keys(&pg, &[], &[], 9, false, |_| ());
            assert!(read.is_err(), "{len}, {value:?}");
        }
    }

    /// The pieces of `scan_runs_with`, added up, are the runs of the keys a
    /// plain scan gives - with runs of one key, of a few and of many leaves,
    /// a run that ends with its leaf, after deletes, and on a tree whose
    /// entries vary in size.
    #[test]
    fn scan_runs_with_counts_the_runs_of_a_scan() {
        type OnRun<'a> = &'a mut dyn FnMut(&[u8], usize) -> Result<()>;
        let runs = |t: &BTree, pg: &Pager, prefix: &[u8], len: usize, f: OnRun<'_>| match len {
            4 => t.scan_runs_with::<4>(pg, prefix, f),
            8 => t.scan_runs_with::<8>(pg, prefix, f),
            12 => t.scan_runs_with::<12>(pg, prefix, f),
            _ => t.scan_runs_with::<13>(pg, prefix, f),
        };
        let path = tmp("scan_runs");
        let mut pg = Pager::open(&path, 32).unwrap();
        let mut rng = Rng(77);
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for a in 0..4u32 {
            for b in 0..40u32 {
                let n = match (a, b % 5) {
                    (3, 0) => 3000,
                    (_, 0) => 700,
                    (_, 1) => 1,
                    (_, 2) => 150 + rng.below(80),
                    _ => 1 + rng.below(12),
                };
                for c in 0..n as u32 {
                    keys.push([be32(a), be32(b), be32(c * 3)].concat());
                }
            }
        }
        let fixed = BTree::with_fixed_shape(0, 12, 0);
        let varied = BTree::new(1);
        for k in &keys {
            fixed.insert(&mut pg, k, &[]).unwrap();
            let v = vec![7u8; k[11] as usize % 3];
            varied.insert(&mut pg, k, &v).unwrap();
        }
        for round in 0..2 {
            for t in [&fixed, &varied] {
                let all = t.scan_prefix(&pg, &[]).unwrap();
                for prefix in [vec![], be32(1).to_vec(), be32(3).to_vec(), be32(9).to_vec()] {
                    for len in [4, 8, 12] {
                        let mut want: Vec<(Vec<u8>, usize)> = Vec::new();
                        for (k, _) in all.iter().filter(|(k, _)| k.starts_with(&prefix)) {
                            match want.last_mut() {
                                Some((head, n)) if head[..len] == k[..len] => *n += 1,
                                _ => want.push((k.clone(), 1)),
                            }
                        }
                        let mut got: Vec<(Vec<u8>, usize)> = Vec::new();
                        runs(t, &pg, &prefix, len, &mut |k, n| {
                            match got.last_mut() {
                                Some((head, m)) if head[..len] == k[..len] => *m += n,
                                _ => got.push((k.to_vec(), n)),
                            }
                            Ok(())
                        })
                        .unwrap();
                        assert_eq!(got, want, "round {round}, {prefix:?}, {len} bytes");
                    }
                }
                // Longer than a key: an error, not a panic.
                assert!(runs(t, &pg, &[], 13, &mut |_, _| Ok(())).is_err());
                // An error of the visitor ends the scan.
                let mut calls = 0;
                let stopped = runs(t, &pg, &[], 4, &mut |_, _| {
                    calls += 1;
                    Err(corrupt("enough"))
                });
                assert!(stopped.is_err() && calls == 1);
            }
            if round == 0 {
                for k in keys.iter().filter(|_| rng.below(3) == 0) {
                    assert!(fixed.delete(&mut pg, k).unwrap());
                    assert!(varied.delete(&mut pg, k).unwrap());
                }
            }
        }
        std::fs::remove_file(&path).ok();
    }

    /// Removes a tree's files, also when an assertion fails.
    struct Rm(std::path::PathBuf);
    impl Drop for Rm {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let mut wal = self.0.clone().into_os_string();
            wal.push(".wal");
            let _ = std::fs::remove_file(std::path::PathBuf::from(wal));
        }
    }

    /// The keys a leaf at a time are those of the scan, whatever else the leaves
    /// hold; a key of another length is an error.
    #[test]
    fn keys_of_leaf_hands_out_every_key_of_the_length() {
        let path = tmp(&format!("keys_of_leaf_{}", std::process::id()));
        let _rm = Rm(path.clone());
        let mut pg = Pager::open(&path, 64).unwrap();
        // Without values, with values of one length, and of several.
        for (root, value) in [|_: usize| 0, |_| 3, |i| i % 5].into_iter().enumerate() {
            let t = BTree::new(root);
            let keys: Vec<[u8; 12]> = (0..2000u32)
                .map(|i| {
                    let mut k = [0; 12];
                    k[8..].copy_from_slice(&be32(i));
                    k
                })
                .collect();
            for (i, k) in keys.iter().enumerate() {
                t.insert(&mut pg, k, &[7; 8][..value(i)]).unwrap();
            }
            let mut cursor = t.cursor_ge(&pg, &keys[5]).unwrap();
            let mut got = Vec::new();
            for most in [1, 2, 1024].into_iter().cycle() {
                let before = got.len();
                let n = cursor.keys_of_leaf(&pg, most, |k: &[u8; 12]| got.push(*k));
                assert_eq!(n.unwrap(), got.len() - before);
                assert!(got.len() - before <= most);
                if got.len() == before {
                    break;
                }
            }
            assert_eq!(got, keys[5..]);
            let mut cursor = t.cursor_ge(&pg, &keys[5]).unwrap();
            assert!(cursor.keys_of_leaf(&pg, 9, |_: &[u8; 8]| ()).is_err());
        }
    }

    #[test]
    fn seek_in_leaf_lands_where_a_fresh_cursor_would() {
        let path = tmp(&format!("seek_in_leaf_{}", std::process::id()));
        let _rm = Rm(path.clone());
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::with_fixed_shape(0, 12, 0);
        let mut rng = Rng(11);
        for _ in 0..6000 {
            let mut k = Vec::with_capacity(12);
            k.extend_from_slice(&be32(rng.below(400) as u32));
            k.extend_from_slice(&be32(rng.below(5) as u32));
            k.extend_from_slice(&be32(rng.below(50) as u32));
            t.insert(&mut pg, &k, b"").unwrap();
        }
        let all: Vec<Vec<u8>> = t
            .scan_prefix(&pg, &[])
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        // Ascending probe keys (as the SPO cursor sees them), some present,
        // some between keys, some far ahead.
        let mut probes: Vec<Vec<u8>> = (0..3000)
            .map(|_| {
                let mut k = Vec::with_capacity(12);
                k.extend_from_slice(&be32(rng.below(420) as u32));
                k.extend_from_slice(&be32(rng.below(6) as u32));
                k.extend_from_slice(&be32(rng.below(60) as u32));
                k
            })
            .collect();
        probes.sort();
        let mut cur = t.cursor_ge(&pg, &[]).unwrap();
        let (mut hits, mut misses) = (0, 0);
        for key in &probes {
            if cur.seek_in_leaf(key).unwrap() {
                hits += 1;
            } else {
                misses += 1;
                cur = t.cursor_ge(&pg, key).unwrap();
            }
            let want = all.iter().find(|k| k.as_slice() >= key.as_slice());
            let got = {
                // Peek without consuming: a copy of the cursor's position.
                let mut probe = LeafCursor {
                    page: cur.page.clone(),
                    layout: cur.layout,
                    shape: cur.shape,
                    off: cur.off,
                    left: cur.left,
                    next_leaf: cur.next_leaf,
                    hops: cur.hops,
                };
                probe.next_entry(&pg).unwrap().map(|(k, _)| k.to_vec())
            };
            assert_eq!(got.as_ref(), want, "probe {key:?}");
        }
        assert!(hits > 1000 && misses > 10, "{hits} hits, {misses} misses");
        // A variable-layout or exhausted cursor never answers.
        let mut end = t.cursor_ge(&pg, &[0xff; 12]).unwrap();
        assert!(!end.seek_in_leaf(&[0xff; 12]).unwrap());
        assert!(!LeafCursor::empty().seek_in_leaf(b"x").unwrap());
    }

    #[test]
    fn fixed_shape_trees_read_like_unshaped_ones() {
        let path = tmp("shaped");
        let mut pg = Pager::open(&path, 32).unwrap();
        let shaped = BTree::with_fixed_shape(0, 12, 0);
        let plain = BTree::new(0); // the same tree, read without the promise
        let mut rng = Rng(7);
        let mut keys = Vec::new();
        for _ in 0..5000 {
            let mut k = Vec::with_capacity(12);
            k.extend_from_slice(&be32(rng.below(50) as u32));
            k.extend_from_slice(&be32(rng.below(6) as u32));
            k.extend_from_slice(&be32(rng.below(300) as u32));
            shaped.insert(&mut pg, &k, b"").unwrap();
            keys.push(k);
        }
        for k in keys.iter().step_by(4) {
            shaped.delete(&mut pg, k).unwrap();
        }
        assert!(
            shaped.insert(&mut pg, b"short", b"").is_err(),
            "wrong key size"
        );
        assert!(
            shaped.insert(&mut pg, &[0u8; 12], b"v").is_err(),
            "wrong value size"
        );
        let mut prefixes: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..200 {
            let mut p = be32(rng.below(52) as u32).to_vec();
            if rng.below(2) == 0 {
                p.extend_from_slice(&be32(rng.below(7) as u32));
            }
            prefixes.push(p);
        }
        prefixes.extend(keys.iter().take(300).cloned());
        let collect = |t: &BTree, p: &[u8]| {
            let mut v = Vec::new();
            t.scan_prefix_with(&pg, p, |k, _| {
                v.push(k.to_vec());
                ControlFlow::Continue(())
            })
            .unwrap();
            v
        };
        for p in &prefixes {
            let want: Vec<Vec<u8>> = shaped
                .scan_prefix(&pg, p)
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            assert_eq!(collect(&shaped, p), want);
            assert_eq!(collect(&plain, p), want);
            assert_eq!(shaped.count_prefix(&pg, p).unwrap(), want.len());
            assert_eq!(shaped.prefix_exists(&pg, p).unwrap(), !want.is_empty());
            if p.len() == 12 {
                assert_eq!(
                    shaped.contains(&pg, p).unwrap(),
                    plain.contains(&pg, p).unwrap()
                );
            }
        }
        // A leaf that only looks uniform (a middle entry's key length is
        // wrong): reads through the shaped tree report corruption.
        let mut id = shaped.root(&pg);
        loop {
            let node = Node::parse(&pg.read_page(id).unwrap()).unwrap();
            if node.is_leaf {
                break;
            }
            id = node.link;
        }
        let mut page = pg.read_page(id).unwrap();
        let count = u16::from_le_bytes([page[5], page[6]]) as usize;
        assert!(count > 3);
        let mid = 7 + (count / 2) * 16;
        page[mid..mid + 2].copy_from_slice(&11u16.to_le_bytes());
        pg.write_page(id, &page).unwrap();
        assert!(shaped
            .scan_prefix_with(&pg, &[], |_, _| ControlFlow::Continue(()))
            .is_err());
        let _ = plain.scan_prefix_with(&pg, &[], |_, _| ControlFlow::Continue(()));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn malformed_pages_are_errors_not_panics() {
        let path = tmp("malformed");
        let mut pg = Pager::open(&path, 32).unwrap();
        let t = BTree::new(0);
        for i in 0..2000u32 {
            t.insert(&mut pg, &be32(i), &be32(i)).unwrap();
        }
        let root = t.root(&pg);
        // An internal root whose entry count runs past the page end.
        let mut page = pg.read_page(root).unwrap();
        assert_eq!(page[0], 0, "2000 keys need an internal root");
        page[5..7].copy_from_slice(&u16::MAX.to_le_bytes());
        pg.write_page(root, &page).unwrap();
        // Entries decode lazily: a descent that stops before the bad region
        // succeeds, one that walks into it is an error — never a panic.
        let _ = t.count_prefix(&pg, &[]);
        assert!(t.get(&pg, &be32(1999)).is_err());
        assert!(t.count_prefix(&pg, &be32(1999)).is_err());
        assert!(t.prefix_exists(&pg, &be32(1999)).is_err());
        assert!(t.cursor_ge(&pg, &be32(1999)).is_err());
        // A child pointer that loops back to the root: the depth guard stops it.
        let node = Node {
            is_leaf: false,
            link: root,
            keys: vec![be32(5).to_vec()],
            vals: Vec::new(),
            children: vec![root],
        };
        pg.write_page(root, &node.serialize()).unwrap();
        assert!(t.get(&pg, &be32(1)).is_err());
        std::fs::remove_file(&path).ok();
    }

    /// A bounded count equals the full one up to its limit, tells any larger
    /// one from them, and does not read the leaves past the one that decides.
    #[test]
    fn a_bounded_count_stops_at_its_limit() {
        let path = tmp("count_within");
        let mut pg = Pager::open(&path, 256).unwrap();
        let t = BTree::with_fixed_shape(0, 8, 0);
        let key = |a: u32, b: u32| {
            let mut k = be32(a).to_vec();
            k.extend_from_slice(&be32(b));
            k
        };
        let runs = [(1, 1u32), (2, 700), (3, 5000), (5, 3)];
        for (a, n) in runs {
            for b in 0..n {
                t.insert(&mut pg, &key(a, b), &[]).unwrap();
            }
        }
        for a in 0..7 {
            let n = t.count_prefix(&pg, &be32(a)).unwrap() as u64;
            for limit in [0, 1, 2, 3, 699, 700, 701, 4999, 5000, u64::MAX] {
                assert_eq!(
                    t.count_prefix_within(&pg, &be32(a), limit).unwrap(),
                    n.min(limit.saturating_add(1)),
                    "{a} within {limit}"
                );
            }
        }
        // Damage the third leaf of the long run: only a count that gets
        // there fails.
        let (mut leaf, _) = t.find_leaf_ge(&pg, &key(3, 0)).unwrap().unwrap();
        for _ in 0..2 {
            leaf = Node::parse(&pg.read_page(leaf).unwrap()).unwrap().link;
        }
        let mut page = pg.read_page(leaf).unwrap();
        page[0] = 0;
        pg.write_page(leaf, &page).unwrap();
        assert!(t.count_prefix(&pg, &be32(3)).is_err());
        assert!(t.count_prefix_within(&pg, &be32(3), u64::MAX).is_err());
        assert_eq!(t.count_prefix_within(&pg, &be32(3), 100).unwrap(), 101);
        std::fs::remove_file(&path).ok();
    }

    // ---- Phase 6 R1 review: nodes split by bytes, never past a page ----------

    type Model = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    /// `t` holds exactly `model`: every key reads back and a full scan is the
    /// model in key order.
    fn assert_matches_model(t: &BTree, pg: &Pager, model: &Model) {
        for (k, v) in model {
            assert_eq!(
                t.get(pg, k).unwrap().as_ref(),
                Some(v),
                "{}-byte key",
                k.len()
            );
        }
        let all = t.iter_all(pg).unwrap();
        assert_eq!(all.len(), model.len());
        assert!(
            all.iter()
                .zip(model)
                .all(|((k, v), (mk, mv))| k == mk && v == mv),
            "the scan differs from the model"
        );
    }

    #[test]
    fn large_keys_split_by_bytes_not_by_count() {
        // Three small keys, then three of 1.4 KB: splitting at the middle
        // *entry* put all three large keys in one half, past the page, and
        // `serialize` panicked (the reviewer's DiskStore repro).
        let path = tmp("large_keys");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let mut model = Model::new();
        let mut keys: Vec<Vec<u8>> = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        keys.extend((b'd'..=b'f').map(|c| vec![c; 1400]));
        for (i, k) in keys.iter().enumerate() {
            t.insert(&mut pg, k, &be32(i as u32)).unwrap();
            model.insert(k.clone(), be32(i as u32).to_vec());
        }
        assert_matches_model(&t, &pg, &model);
        // Keys of every size up to the limit, in an order that lands large
        // keys next to each other in leaves and in internal nodes.
        for i in 0..400u32 {
            let len = [4, 7, 300, 1000, 1400, 1800, MAX_KEY_LEN][i as usize % 7];
            let mut k = vec![b'k'; len];
            k[..4].copy_from_slice(&be32(i.wrapping_mul(2_654_435_761)));
            t.insert(&mut pg, &k, &be32(i)).unwrap();
            model.insert(k, be32(i).to_vec());
        }
        assert_matches_model(&t, &pg, &model);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn random_large_entries_never_overflow_a_page() {
        // Random inserts, replacements and deletes of keys up to MAX_KEY_LEN and
        // values up to what fits a page: every split and every rebalance must
        // leave each node within its page (no panic) and the tree exact.
        let path = tmp("random_large");
        let mut pg = Pager::open(&path, 64).unwrap();
        let mut rng = Rng(0x000B_16E7_7EE5);
        let t = BTree::new(0);
        let mut model = Model::new();
        let mut live: Vec<Vec<u8>> = Vec::new();
        for step in 0..2500 {
            if rng.below(10) < 7 || live.is_empty() {
                let klen = match rng.below(4) {
                    0 => 1 + rng.below(24),
                    1 => 100 + rng.below(700),
                    _ => 1000 + rng.below(MAX_KEY_LEN - 999),
                };
                let k = if !live.is_empty() && rng.below(5) == 0 {
                    live[rng.below(live.len())].clone() // replace a value
                } else {
                    rng.bytes(klen)
                };
                let room = PAGE_SIZE - 7 - 2 - k.len() - 2;
                let vlen = match rng.below(3) {
                    0 => rng.below(8),
                    1 => rng.below(room + 1),
                    _ => room - rng.below(room.min(40) + 1),
                };
                let v = rng.bytes(vlen);
                t.insert(&mut pg, &k, &v).unwrap();
                if model.insert(k.clone(), v).is_none() {
                    live.push(k);
                }
            } else {
                let k = live.swap_remove(rng.below(live.len()));
                assert!(t.delete(&mut pg, &k).unwrap());
                model.remove(&k);
            }
            if step % 250 == 0 {
                assert_matches_model(&t, &pg, &model);
            }
        }
        assert_matches_model(&t, &pg, &model);
        while let Some(k) = live.pop() {
            assert!(t.delete(&mut pg, &k).unwrap());
            model.remove(&k);
        }
        assert_matches_model(&t, &pg, &model);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn page_sized_values_split_three_ways() {
        // A value that nearly fills a page, inserted between two that together
        // fill one: no two-way split fits, the leaf splits in three.
        let path = tmp("three_way");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        let mut model = Model::new();
        let half = (PAGE_SIZE - 7) / 2 - 2 - 8 - 2;
        let full = PAGE_SIZE - 7 - 2 - 8 - 2;
        for (k, vlen) in [(1u64, half), (3, half), (2, full)] {
            let v = vec![k as u8; vlen];
            t.insert(&mut pg, &k.to_be_bytes(), &v).unwrap();
            model.insert(k.to_be_bytes().to_vec(), v);
        }
        assert_matches_model(&t, &pg, &model);
        // Ascending page-sized values (the VList index's compact pattern).
        for k in 10u64..60 {
            let v = vec![k as u8; if k % 3 == 0 { full } else { half + 9 }];
            t.insert(&mut pg, &k.to_be_bytes(), &v).unwrap();
            model.insert(k.to_be_bytes().to_vec(), v);
        }
        assert_matches_model(&t, &pg, &model);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_key_longer_than_the_limit_is_an_error() {
        let path = tmp("key_limit");
        let mut pg = Pager::open(&path, 64).unwrap();
        let t = BTree::new(0);
        t.insert(&mut pg, &vec![b'k'; MAX_KEY_LEN], b"v").unwrap();
        assert!(t
            .insert(&mut pg, &vec![b'l'; MAX_KEY_LEN + 1], b"v")
            .is_err());
        assert_eq!(t.iter_all(&pg).unwrap().len(), 1);
        std::fs::remove_file(&path).ok();
    }
}
