//! A place in a B+ tree of 12-byte keys that is kept from one search to the
//! next, so that a search near the last one does not start at the root.
//!
//! A search from the root asks the page cache for a page of each level and
//! compares some eight keys in each. Those of a query follow each other:
//! subjects that ascend are found in the same leaf, or in another one of the
//! same parent. A [`KeyWalk`] holds the leaf it came to last and the inner nodes
//! above it, each with the range of keys that lie under it, and starts at the
//! lowest one that has the key it is asked for. A search from the root would
//! come there, too, so the two find the same, in whatever order the keys are
//! asked for; one that has nothing to do with the last one pays a comparison for
//! each level more.
//!
//! The pages are the shared ones of the page cache as they were when they were
//! read; who keeps a walk makes sure that no page has changed since
//! ([`Pager::write_generation`]).

use std::sync::Arc;

use crate::error::Result;

use super::super::pager::{Page, PageId, Pager};
use super::{corrupt, odd_entry, u16_in, BTree, Layout, NodeView, MAX_DEPTH};

/// A key as the number that its 12 bytes are, which is in the order of the tree.
pub(in crate::kvstore) type Key = u128;

/// Above all keys.
const END: Key = 1 << 96;

#[inline(always)]
fn number(key: &[u8]) -> Result<Key> {
    let Ok(&[a, b, c, d, e, f, g, h, i, j, k, l]) = <&[u8; 12]>::try_from(key) else {
        return Err(odd_entry());
    };
    let high = u64::from_be_bytes([a, b, c, d, e, f, g, h]);
    Ok(Key::from(high) << 32 | Key::from(u32::from_be_bytes([i, j, k, l])))
}

/// A node on the way, and which keys lie under it: those from `from` on that are
/// below `to`.
struct Node {
    page: Arc<Page>,
    is_leaf: bool,
    link: PageId,
    count: usize,
    layout: Layout,
    from: Key,
    to: Key,
}

impl Node {
    fn read(tree: &BTree, pager: &Pager, id: PageId, from: Key, to: Key) -> Result<Node> {
        let page = pager.read_page_shared(id)?;
        let view = tree.view(&page[..])?;
        let (is_leaf, link, count, layout) = (view.is_leaf, view.link, view.count, view.layout);
        Ok(Node {
            page,
            is_leaf,
            link,
            count,
            layout,
            from,
            to,
        })
    }

    #[inline(always)]
    fn has(&self, key: Key) -> bool {
        self.from <= key && key < self.to
    }

    fn view(&self) -> NodeView<'_> {
        NodeView {
            page: &self.page[..],
            is_leaf: self.is_leaf,
            link: self.link,
            count: self.count,
            layout: self.layout,
        }
    }

    /// Key `i`. (Of a node of the usual layout, whose keys are a load and a
    /// comparison each.)
    #[inline(always)]
    fn key(&self, i: usize) -> Result<Key> {
        match self.layout {
            Layout::Uniform {
                stride, klen: 12, ..
            } => {
                let entry = &self.page[7 + i * stride..][..14];
                if u16_in(entry, 0) != 12 {
                    return Err(odd_entry());
                }
                number(&entry[2..])
            }
            _ => {
                let entry = self.view().entry(i)?;
                let klen = u16_in(&self.page[..], entry.start);
                number(&self.page[entry][2..2 + klen])
            }
        }
    }

    /// The first of the entries `from .. to` whose key `before` does not hold on,
    /// which holds up to some key and on none after it; `to` if there is none.
    #[inline(always)]
    fn first(&self, mut from: usize, mut to: usize, before: impl Fn(Key) -> bool) -> Result<usize> {
        while from < to {
            let mid = (from + to) / 2;
            if before(self.key(mid)?) {
                from = mid + 1;
            } else {
                to = mid;
            }
        }
        Ok(from)
    }
}

/// See the module docs.
#[derive(Default)]
pub(in crate::kvstore) struct KeyWalk {
    /// The inner nodes from the root down to the parent of `leaf`.
    above: Vec<Node>,
    leaf: Option<Node>,
    /// In `leaf`: the first entry that is not before the last key sought.
    at: usize,
    /// How many pages it asked for.
    #[cfg(test)]
    pages: usize,
}

/// How many entries of a leaf are looked at one by one before the next key is
/// searched for: that of a neighbour is among the next few.
const NEXT: usize = 4;

impl KeyWalk {
    /// Hand the keys of `tree` from `first` to `last` to `f`, ascending. (After an
    /// error the walk is of no use any more.)
    #[inline]
    pub(in crate::kvstore) fn keys(
        &mut self,
        tree: &BTree,
        pager: &Pager,
        first: Key,
        last: Key,
        mut f: impl FnMut(Key),
    ) -> Result<()> {
        // (No key is above that; the last leaf's end is.)
        let last = last.min(END - 1);
        let mut from = first;
        loop {
            self.seek(tree, pager, from)?;
            let Some(leaf) = &self.leaf else {
                return Ok(());
            };
            while self.at < leaf.count {
                let key = leaf.key(self.at)?;
                if key > last {
                    return Ok(());
                }
                f(key);
                self.at += 1;
            }
            // (The next leaf is asked for by the least key it may have, which
            // is above `from`: so this ends, whatever the pages say.)
            if leaf.to > last {
                return Ok(());
            }
            from = leaf.to;
        }
    }

    /// Go to the first entry that is not before `key` in the leaf that has it.
    #[inline]
    fn seek(&mut self, tree: &BTree, pager: &Pager, key: Key) -> Result<()> {
        let before = |k: Key| k < key;
        if let Some(leaf) = self.leaf.as_ref().filter(|leaf| leaf.has(key)) {
            // From the entry of the last search on, unless it is behind that.
            let mut from = self.at;
            if from > 0 && !before(leaf.key(from - 1)?) {
                self.at = leaf.first(0, from, before)?;
                return Ok(());
            }
            for _ in 0..NEXT {
                if from == leaf.count || !before(leaf.key(from)?) {
                    self.at = from;
                    return Ok(());
                }
                from += 1;
            }
            self.at = leaf.first(from, leaf.count, before)?;
            return Ok(());
        }
        self.descend(tree, pager, key)?;
        if let Some(leaf) = &self.leaf {
            self.at = leaf.first(0, leaf.count, before)?;
        }
        Ok(())
    }

    /// Go to the leaf that has `key`, from the lowest node at hand that does.
    /// (None in an empty tree.)
    fn descend(&mut self, tree: &BTree, pager: &Pager, key: Key) -> Result<()> {
        self.leaf = None;
        while self.above.last().is_some_and(|node| !node.has(key)) {
            self.above.pop();
        }
        let mut next = match self.above.last() {
            Some(node) => Self::child(node, key)?,
            None => (tree.root(pager), 0, END),
        };
        while next.0 != 0 {
            #[cfg(test)]
            {
                self.pages += 1;
            }
            let node = Node::read(tree, pager, next.0, next.1, next.2)?;
            if node.is_leaf {
                self.leaf = Some(node);
                return Ok(());
            }
            if self.above.len() + 1 >= MAX_DEPTH {
                return Err(corrupt("tree deeper than the depth limit (a cycle?)"));
            }
            next = Self::child(&node, key)?;
            self.above.push(node);
        }
        match self.above.last() {
            Some(_) => Err(corrupt("an internal node without a child")),
            None => Ok(()),
        }
    }

    /// The child of `node` to go to for `key`, and which keys lie under it.
    fn child(node: &Node, key: Key) -> Result<(PageId, Key, Key)> {
        let i = node.first(0, node.count, |k| k <= key)?;
        let from = if i == 0 { node.from } else { node.key(i - 1)? };
        let to = if i == node.count {
            node.to
        } else {
            node.key(i)?
        };
        Ok((node.view().child(i)?, from.max(node.from), to.min(node.to)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvstore::store::key3;

    struct File(std::path::PathBuf);

    impl File {
        fn new(tag: &str) -> File {
            let name = format!("gstore_key_walk_{tag}_{}.kv", std::process::id());
            let file = File(std::env::temp_dir().join(name));
            file.remove();
            file
        }

        fn remove(&self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("kv.wal"));
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            self.remove();
        }
    }

    /// A linear congruential generator.
    fn random(seed: u64) -> impl FnMut(u32) -> u32 {
        let mut state = seed;
        move |n| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % u64::from(n)) as u32
        }
    }

    fn key((a, b, c): (u32, u32, u32)) -> Key {
        number(&key3(a, b, c)).unwrap()
    }

    fn walked(walk: &mut KeyWalk, tree: &BTree, pager: &Pager, from: Key, to: Key) -> Vec<Key> {
        let mut found = Vec::new();
        let done = walk.keys(tree, pager, from, to, |k| found.push(k));
        done.map(|()| found).unwrap()
    }

    /// Whatever was asked for before, a walk finds the keys of a range that the
    /// tree has: near the last one, before it, far from it, across leaves, in a
    /// tree that writes have made uneven, and in one without a declared shape.
    #[test]
    fn a_walk_finds_what_a_search_from_the_root_finds() {
        let file = File::new("random");
        let mut pager = Pager::open(&file.0, 8).unwrap();
        let mut random = random(7);
        for (slot, tree) in [BTree::with_fixed_shape(0, 12, 0), BTree::new(1)]
            .into_iter()
            .enumerate()
        {
            let mut keys = std::collections::BTreeSet::new();
            assert!(walked(&mut KeyWalk::default(), &tree, &pager, 0, END).is_empty());
            for round in 0..6 {
                for _ in 0..[9_000, 1, 4_000, 0, 5_000, 8_000][round] {
                    let k = (random(3_000), random(4), random(9));
                    if round % 2 == 0 {
                        keys.insert(key(k));
                        tree.insert(&mut pager, &key3(k.0, k.1, k.2), b"").unwrap();
                    } else if keys.remove(&key(k)) {
                        assert!(tree.delete(&mut pager, &key3(k.0, k.1, k.2)).unwrap());
                    }
                }
                if round == 3 {
                    // Leaves without an entry in the middle.
                    for k in keys.split_off(&key((1_000, 0, 0))) {
                        let bytes = k.to_be_bytes();
                        assert!(tree.delete(&mut pager, &bytes[4..]).unwrap());
                    }
                }
                let mut walk = KeyWalk::default();
                let mut s = 0u32;
                for _ in 0..3_000 {
                    s = match random(8) {
                        0 => random(3_100),
                        1 => s.saturating_sub(random(3)),
                        2 => s + random(200),
                        _ => s + random(3),
                    } % 3_100;
                    let p = random(4);
                    let (from, to) = match random(6) {
                        0 => (key((s, 0, 0)), key((s, u32::MAX, u32::MAX))),
                        1 => (key((s, p, 4)), key((s, p, 4))),
                        2 if random(20) == 0 => (key((s, 0, 0)), key((s + 400, 0, 0))),
                        _ => (key((s, p, 0)), key((s, p, u32::MAX))),
                    };
                    let want: Vec<Key> = keys.range(from..=to).copied().collect();
                    let found = walked(&mut walk, &tree, &pager, from, to);
                    assert_eq!(
                        found, want,
                        "tree {slot}, round {round}: {from:x} to {to:x}"
                    );
                }
                let all: Vec<Key> = keys.iter().copied().collect();
                assert_eq!(walked(&mut walk, &tree, &pager, 0, END), all);
            }
        }
    }

    /// Ascending keys take a page for each leaf that has one and for each inner
    /// node above those, however many they are; far ones a page each; and none
    /// takes more than a search from the root.
    #[test]
    fn a_walk_reads_no_page_twice_for_ascending_keys() {
        let file = File::new("pages");
        let mut pager = Pager::open(&file.0, 4_096).unwrap();
        let tree = BTree::with_fixed_shape(0, 12, 0);
        const KEYS: u32 = 60_000;
        for s in 0..KEYS {
            tree.insert(&mut pager, &key3(s, 0, 0), b"").unwrap();
        }
        let pages = |subjects: &mut dyn Iterator<Item = u32>| {
            let mut walk = KeyWalk::default();
            for s in subjects {
                let k = key((s, 0, 0));
                assert_eq!(walked(&mut walk, &tree, &pager, k, k), [k]);
            }
            walk.pages
        };
        let levels = pages(&mut [KEYS / 2].into_iter());
        assert_eq!(levels, 3);
        let all = pages(&mut (0..KEYS));
        let mut leaves = 0;
        let mut next = Some(tree.leaf_for(&pager, &key3(0, 0, 0)).unwrap().unwrap().1);
        while let Some(leaf) = next {
            leaves += 1;
            let link = tree.view(&leaf[..]).unwrap().link();
            next = (link != 0).then(|| pager.read_page_shared(link).unwrap());
        }
        // The root, its few children, and the leaves.
        assert!(
            (leaves + 2..leaves + 8).contains(&all),
            "{all} for {leaves}"
        );
        // One in each fourth leaf or so.
        let far = KEYS as usize / leaves * 4;
        let subjects = (0..KEYS).step_by(far);
        let searches = subjects.len();
        let apart = pages(&mut subjects.clone());
        assert!(apart <= searches + 8, "{apart} for {searches}");
        assert!(pages(&mut subjects.rev()) <= searches + 8);
        // To and fro between the ends of the tree.
        let ends = (0..100).map(|i| if i % 2 == 0 { i } else { KEYS - i });
        assert!(pages(&mut ends.into_iter()) <= 100 * levels);
    }
}
