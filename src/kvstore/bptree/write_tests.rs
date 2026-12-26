//! The writes that edit a leaf's page in place, against the same writes done
//! node by node: `whole_nodes` parses every node on the way, changes the
//! parsed form and serializes it, as the tree did before it edited pages. Both
//! must leave the same bytes on every page, in the same page numbers, and mark
//! the same pages for the log. Then what a malformed page does to a write.

use super::tests::{Rng, NODES_PARSED};
use super::*;

/// Insert and delete by parsing and serializing whole nodes.
mod whole_nodes {
    use super::*;

    fn parse(page: &Page) -> Node {
        Node::parse(page).unwrap()
    }

    pub fn insert(t: &BTree, pager: &mut Pager, key: &[u8], val: &[u8]) -> Result<()> {
        let root = t.root(pager);
        if root == 0 {
            return t.insert(pager, key, val);
        }
        let splits = insert_rec(t, pager, root, key, val)?;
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
            t.set_root(pager, new_root);
        }
        Ok(())
    }

    fn insert_rec(
        t: &BTree,
        pager: &mut Pager,
        page: PageId,
        key: &[u8],
        val: &[u8],
    ) -> Result<Split> {
        let mut node = parse(&pager.read_page(page)?);
        if node.is_leaf {
            match node.keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                Ok(i) => node.vals[i] = val.to_vec(),
                Err(i) => {
                    node.keys.insert(i, key.to_vec());
                    node.vals.insert(i, val.to_vec());
                }
            }
            if node.size() <= PAGE_SIZE {
                pager.write_page(page, &node.serialize())?;
                Ok(Vec::new())
            } else {
                t.split_leaf(pager, page, node)
            }
        } else {
            let pos = node.keys.partition_point(|k| k.as_slice() <= key);
            let child = node.children_vec()[pos];
            let splits = insert_rec(t, pager, child, key, val)?;
            if splits.is_empty() {
                return Ok(splits);
            }
            for (j, (sep, right)) in splits.into_iter().enumerate() {
                node.keys.insert(pos + j, sep);
                node.children.insert(pos + j, right);
            }
            if node.size() <= PAGE_SIZE {
                pager.write_page(page, &node.serialize())?;
                Ok(Vec::new())
            } else {
                t.split_internal(pager, page, node)
            }
        }
    }

    pub fn delete(t: &BTree, pager: &mut Pager, key: &[u8]) -> Result<bool> {
        let root = t.root(pager);
        if root == 0 || !delete_rec(pager, root, key)? {
            return Ok(false);
        }
        let node = parse(&pager.read_page(root)?);
        if node.keys.is_empty() {
            t.set_root(pager, if node.is_leaf { 0 } else { node.link });
            pager.free(root)?;
        }
        Ok(true)
    }

    fn delete_rec(pager: &mut Pager, page: PageId, key: &[u8]) -> Result<bool> {
        let mut node = parse(&pager.read_page(page)?);
        if node.is_leaf {
            return match node.keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                Ok(i) => {
                    node.keys.remove(i);
                    node.vals.remove(i);
                    write_node(pager, page, &node)?;
                    Ok(true)
                }
                Err(_) => Ok(false),
            };
        }
        let ci = node.keys.partition_point(|k| k.as_slice() <= key);
        let child_page = node.children_vec()[ci];
        let removed = delete_rec(pager, child_page, key)?;
        if removed {
            let child = parse(&pager.read_page(child_page)?);
            if child.size() < UNDERFLOW_BYTES {
                rebalance(pager, &mut node, page, ci)?;
            }
        }
        Ok(removed)
    }

    fn set_children(node: &mut Node, all: Vec<PageId>) {
        node.link = all[0];
        node.children = all[1..].to_vec();
    }

    /// Repair an underfull child at index `ci` (in the parent's full child
    /// vector) by borrowing one entry from a sibling, or merging with one. The
    /// parent is mutated in place and written back here; sibling/child pages are
    /// rewritten and any emptied page is freed. Projected sizes are checked
    /// exactly so a node never overflows its page.
    fn rebalance(
        pager: &mut Pager,
        parent: &mut Node,
        parent_page: PageId,
        ci: usize,
    ) -> Result<()> {
        let all = parent.children_vec();
        let child = parse(&pager.read_page(all[ci])?);

        // Borrow from the left sibling.
        if ci > 0 {
            let left = parse(&pager.read_page(all[ci - 1])?);
            if left.keys.len() >= 2 {
                let entry = boundary_bytes(&left, left.keys.len() - 1);
                let sep_len = parent.keys[ci - 1].len();
                let child_gain = if child.is_leaf { entry } else { 6 + sep_len };
                // Either way the left sibling's last key becomes the separator.
                let new_sep = left.keys[left.keys.len() - 1].len();
                if left.size() - entry >= UNDERFLOW_BYTES
                    && child.size() + child_gain <= PAGE_SIZE
                    && parent.size() - sep_len + new_sep <= PAGE_SIZE
                {
                    borrow_from_left(pager, parent, ci)?;
                    write_node(pager, parent_page, parent)?;
                    return Ok(());
                }
            }
        }
        // Borrow from the right sibling.
        if ci + 1 < all.len() {
            let right = parse(&pager.read_page(all[ci + 1])?);
            if right.keys.len() >= 2 {
                let entry = boundary_bytes(&right, 0);
                let sep_len = parent.keys[ci].len();
                let child_gain = if child.is_leaf { entry } else { 6 + sep_len };
                // A leaf's new separator is the right sibling's second key, an
                // internal node's its first (which moves up).
                let new_sep = right.keys[usize::from(child.is_leaf)].len();
                if right.size() - entry >= UNDERFLOW_BYTES
                    && child.size() + child_gain <= PAGE_SIZE
                    && parent.size() - sep_len + new_sep <= PAGE_SIZE
                {
                    borrow_from_right(pager, parent, ci)?;
                    write_node(pager, parent_page, parent)?;
                    return Ok(());
                }
            }
        }
        // Merge with the left sibling.
        if ci > 0 {
            let left = parse(&pager.read_page(all[ci - 1])?);
            let merged = if child.is_leaf {
                left.size() + child.size() - 7
            } else {
                left.size() + child.size() - 1 + parent.keys[ci - 1].len()
            };
            if merged <= PAGE_SIZE {
                merge_into_left(pager, parent, ci)?;
                write_node(pager, parent_page, parent)?;
                return Ok(());
            }
        }
        // Merge the right sibling into the child.
        if ci + 1 < all.len() {
            let right = parse(&pager.read_page(all[ci + 1])?);
            let merged = if child.is_leaf {
                child.size() + right.size() - 7
            } else {
                child.size() + right.size() - 1 + parent.keys[ci].len()
            };
            if merged <= PAGE_SIZE {
                merge_right_into(pager, parent, ci)?;
                write_node(pager, parent_page, parent)?;
                return Ok(());
            }
        }
        // No feasible rebalance (e.g. lone huge entries): leave the node
        // underfull. The tree stays correct, only slightly less compact.
        Ok(())
    }

    /// Move the left sibling's last entry into the front of child `ci`.
    fn borrow_from_left(pager: &mut Pager, parent: &mut Node, ci: usize) -> Result<()> {
        let all = parent.children_vec();
        let (lp, cp) = (all[ci - 1], all[ci]);
        let mut left = parse(&pager.read_page(lp)?);
        let mut child = parse(&pager.read_page(cp)?);
        if child.is_leaf {
            let k = left.keys.pop().unwrap();
            let v = left.vals.pop().unwrap();
            child.keys.insert(0, k);
            child.vals.insert(0, v);
            parent.keys[ci - 1] = child.keys[0].clone();
        } else {
            let sep = parent.keys[ci - 1].clone();
            let mut left_all = left.children_vec();
            let moved = left_all.pop().unwrap();
            let lk = left.keys.pop().unwrap();
            set_children(&mut left, left_all);
            child.keys.insert(0, sep);
            let mut child_all = child.children_vec();
            child_all.insert(0, moved);
            set_children(&mut child, child_all);
            parent.keys[ci - 1] = lk;
        }
        write_node(pager, lp, &left)?;
        write_node(pager, cp, &child)?;
        Ok(())
    }

    /// Move the right sibling's first entry onto the end of child `ci`.
    fn borrow_from_right(pager: &mut Pager, parent: &mut Node, ci: usize) -> Result<()> {
        let all = parent.children_vec();
        let (cp, rp) = (all[ci], all[ci + 1]);
        let mut child = parse(&pager.read_page(cp)?);
        let mut right = parse(&pager.read_page(rp)?);
        if child.is_leaf {
            let k = right.keys.remove(0);
            let v = right.vals.remove(0);
            child.keys.push(k);
            child.vals.push(v);
            parent.keys[ci] = right.keys[0].clone();
        } else {
            let sep = parent.keys[ci].clone();
            child.keys.push(sep);
            let mut right_all = right.children_vec();
            let moved = right_all.remove(0);
            let rk = right.keys.remove(0);
            set_children(&mut right, right_all);
            let mut child_all = child.children_vec();
            child_all.push(moved);
            set_children(&mut child, child_all);
            parent.keys[ci] = rk;
        }
        write_node(pager, cp, &child)?;
        write_node(pager, rp, &right)?;
        Ok(())
    }

    /// Merge child `ci` into its left sibling (`ci-1`); free child `ci`'s page.
    fn merge_into_left(pager: &mut Pager, parent: &mut Node, ci: usize) -> Result<()> {
        let all = parent.children_vec();
        let (lp, cp) = (all[ci - 1], all[ci]);
        let mut left = parse(&pager.read_page(lp)?);
        let child = parse(&pager.read_page(cp)?);
        if child.is_leaf {
            left.keys.extend(child.keys);
            left.vals.extend(child.vals);
            left.link = child.link;
        } else {
            let sep = parent.keys[ci - 1].clone();
            let mut left_all = left.children_vec();
            left_all.extend(child.children_vec());
            left.keys.push(sep);
            left.keys.extend(child.keys);
            set_children(&mut left, left_all);
        }
        parent.keys.remove(ci - 1);
        parent.children.remove(ci - 1);
        write_node(pager, lp, &left)?;
        pager.free(cp)?;
        Ok(())
    }

    /// Merge the right sibling (`ci+1`) into child `ci`; free the right page.
    fn merge_right_into(pager: &mut Pager, parent: &mut Node, ci: usize) -> Result<()> {
        let all = parent.children_vec();
        let (cp, rp) = (all[ci], all[ci + 1]);
        let mut child = parse(&pager.read_page(cp)?);
        let right = parse(&pager.read_page(rp)?);
        if child.is_leaf {
            child.keys.extend(right.keys);
            child.vals.extend(right.vals);
            child.link = right.link;
        } else {
            let sep = parent.keys[ci].clone();
            let mut child_all = child.children_vec();
            child_all.extend(right.children_vec());
            child.keys.push(sep);
            child.keys.extend(right.keys);
            set_children(&mut child, child_all);
        }
        parent.keys.remove(ci);
        parent.children.remove(ci);
        write_node(pager, cp, &child)?;
        pager.free(rp)?;
        Ok(())
    }
}

/// Two files under a temporary directory, removed when dropped (also when an
/// assertion fails).
struct Files(std::path::PathBuf);

impl Files {
    fn new(tag: &str) -> Files {
        let dir = std::env::temp_dir().join(format!("gstore_bt_w_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Files(dir)
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The same trees in two files: `edited` written by [`BTree`], `parsed` by
/// [`whole_nodes`].
struct Twins {
    files: Files,
    edited: Pager,
    parsed: Pager,
}

impl Twins {
    fn new(tag: &str, capacity: usize) -> Twins {
        let files = Files::new(tag);
        Twins {
            edited: Pager::open(files.path("edited.kv"), capacity).unwrap(),
            parsed: Pager::open(files.path("parsed.kv"), capacity).unwrap(),
            files,
        }
    }

    fn insert(&mut self, t: &BTree, key: &[u8], val: &[u8]) {
        t.insert(&mut self.edited, key, val).unwrap();
        whole_nodes::insert(t, &mut self.parsed, key, val).unwrap();
    }

    fn delete(&mut self, t: &BTree, key: &[u8]) -> bool {
        let removed = t.delete(&mut self.edited, key).unwrap();
        assert_eq!(
            whole_nodes::delete(t, &mut self.parsed, key).unwrap(),
            removed
        );
        removed
    }

    /// The two files have as many pages, and as many of them wait for the next
    /// commit.
    fn assert_equal_counts(&self, what: impl std::fmt::Display) {
        assert_eq!(
            (self.edited.page_count(), self.edited.dirty_pages()),
            (self.parsed.page_count(), self.parsed.dirty_pages()),
            "{what}: pages, pages to commit"
        );
    }

    /// Every page of the two files holds the same bytes.
    fn assert_equal(&self, what: impl std::fmt::Display) {
        self.assert_equal_counts(&what);
        let pages = self.parsed.page_count();
        for id in 1..pages {
            let (a, b) = (
                self.edited.read_page_shared(id).unwrap(),
                self.parsed.read_page_shared(id).unwrap(),
            );
            assert!(a == b, "{what}: page {id} of {pages} differs");
        }
    }

    /// Commit both; the files, headers and free lists included, are the same.
    fn assert_equal_files(&mut self, what: impl std::fmt::Display) {
        self.edited.flush().unwrap();
        self.parsed.flush().unwrap();
        let bytes = |name| std::fs::read(self.files.path(name)).unwrap();
        assert!(bytes("edited.kv") == bytes("parsed.kv"), "{what}: files");
    }
}

/// One kind of tree of the random test: its handle and how to make an entry.
struct Kind {
    tree: BTree,
    entry: fn(&mut Rng) -> (Vec<u8>, Vec<u8>),
}

fn kinds() -> Vec<Kind> {
    vec![
        // A triple index: 12-byte keys of a small id space, no value.
        Kind {
            tree: BTree::with_fixed_shape(0, 12, 0),
            entry: |r| {
                let ids = [r.below(30), r.below(5), r.below(400)];
                (ids.map(|i| be32(i as u32)).concat(), Vec::new())
            },
        },
        // A dictionary: strings with a shared head, an id.
        Kind {
            tree: BTree::new(1),
            entry: |r| {
                let n = r.below(100);
                let key = format!("<http://ex/{}{}>", "x".repeat(n), r.below(40));
                (key.into_bytes(), be32(r.next() as u32).to_vec())
            },
        },
        // Fixed keys, values of any size: replacing one moves the rest.
        Kind {
            tree: BTree::new(2),
            entry: |r| {
                let n = r.below(60) * r.below(3);
                (be32(r.below(1500) as u32).to_vec(), r.bytes(n))
            },
        },
        // Entries of up to a page: leaves of one entry, splits in three,
        // nodes that no sibling can help.
        Kind {
            tree: BTree::new(3),
            entry: |r| {
                let klen = match r.below(3) {
                    0 => 1 + r.below(30),
                    1 => 200 + r.below(800),
                    _ => MAX_KEY_LEN - r.below(500),
                };
                let mut key = r.bytes(klen);
                key[0] = r.below(6) as u8;
                let room = NODE_ROOM - 4 - klen;
                let vlen = match r.below(3) {
                    0 => r.below(8),
                    1 => r.below(room + 1),
                    _ => room - r.below(room.min(40) + 1),
                };
                (key, r.bytes(vlen))
            },
        },
    ]
}

#[test]
fn in_place_writes_leave_the_bytes_of_whole_node_writes() {
    for seed in 1..=4u64 {
        let mut rng = Rng(0x0B7E_E000 + seed);
        let mut twins = Twins::new(&format!("random_{seed}"), 48);
        let kinds = kinds();
        let mut live: Vec<std::collections::BTreeSet<Vec<u8>>> = vec![Default::default(); 4];
        // Chances of an insert in ten, and whether deletes run along the keys
        // or jump: growing, steady, shrinking to nothing, and growing again
        // from the free list.
        let phases = [(9, false), (5, false), (2, true), (9, false), (1, false)];
        let mut step = 0;
        for (inserts, along) in phases {
            let mut at = vec![Vec::new(); 4];
            for _ in 0..1200 {
                let i = rng.below(kinds.len());
                let Kind { tree, entry } = &kinds[i];
                let (key, val) = entry(&mut rng);
                if rng.below(10) < inserts {
                    twins.insert(tree, &key, &val);
                    live[i].insert(key);
                } else {
                    // Now and then a key the tree does not hold.
                    let from = if along { &at[i] } else { &key };
                    let next = live[i].range(from.clone()..).next().cloned();
                    let key = match next {
                        Some(next) if rng.below(20) > 0 => next,
                        _ => key,
                    };
                    assert_eq!(twins.delete(tree, &key), live[i].remove(&key));
                    at[i] = key;
                }
                step += 1;
                let what = format_args!("seed {seed}, step {step}");
                twins.assert_equal_counts(what);
                if step % 16 == 0 {
                    twins.assert_equal(what);
                }
                if rng.below(400) == 0 {
                    twins.assert_equal_files(format_args!("seed {seed}, step {step}"));
                }
            }
        }
        for (Kind { tree, .. }, live) in kinds.iter().zip(&live) {
            let held: Vec<Vec<u8>> = tree
                .iter_all(&twins.edited)
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            assert!(held.iter().eq(live), "seed {seed}: the keys");
        }
        // Down to nothing.
        for (i, Kind { tree, .. }) in kinds.iter().enumerate() {
            let mut keys: Vec<_> = live[i].iter().cloned().collect();
            if i % 2 == 0 {
                keys.reverse();
            }
            for key in keys {
                assert!(twins.delete(tree, &key));
                step += 1;
                if step % 16 == 0 {
                    twins.assert_equal(format_args!("seed {seed}, step {step}"));
                }
            }
            assert_eq!(tree.root(&twins.edited), 0);
        }
        twins.assert_equal_files(format_args!("seed {seed}, end"));
    }
}

#[test]
fn a_node_that_was_underfull_before_is_repaired_by_the_next_delete_below_it() {
    // A bulk-built tree may end in an inner node of few entries. No delete
    // changes that node, yet the first one to pass through it repairs it.
    let mut twins = Twins::new("underfull", 64);
    let t = BTree::with_fixed_shape(0, 12, 0);
    let key = |i: u32| [be32(i), be32(0), be32(0)].concat();
    const LEAVES: u32 = 150;
    for pager in [&mut twins.edited, &mut twins.parsed] {
        let ids: Vec<PageId> = (0..LEAVES).map(|_| pager.alloc().unwrap()).collect();
        for (n, &id) in ids.iter().enumerate() {
            let mut leaf = Node::leaf();
            leaf.link = ids.get(n + 1).copied().unwrap_or(0);
            for i in 0..100 {
                leaf.keys.push(key(n as u32 * 100 + i));
                leaf.vals.push(Vec::new());
            }
            write_node(pager, id, &leaf).unwrap();
        }
        let mut inner = |from: usize, to: usize| {
            let id = pager.alloc().unwrap();
            let node = Node {
                is_leaf: false,
                link: ids[from],
                keys: (from + 1..to).map(|n| key(n as u32 * 100)).collect(),
                vals: Vec::new(),
                children: ids[from + 1..to].to_vec(),
            };
            assert_eq!(node.size() < UNDERFLOW_BYTES, to - from < 20);
            write_node(pager, id, &node).unwrap();
            id
        };
        let (left, right) = (inner(0, 145), inner(145, LEAVES as usize));
        let root = pager.alloc().unwrap();
        let node = Node {
            is_leaf: false,
            link: left,
            keys: vec![key(14_500)],
            vals: Vec::new(),
            children: vec![right],
        };
        write_node(pager, root, &node).unwrap();
        t.set_root(pager, root);
    }
    twins.assert_equal("built");
    let root = twins.edited.read_page(t.root(&twins.edited)).unwrap();
    assert!(twins.delete(&t, &key(14_710)));
    twins.assert_equal("one delete");
    let after = twins.edited.read_page(t.root(&twins.edited)).unwrap();
    assert!(root != after, "the inner node borrowed from its neighbour");
    for i in (0..15_000).step_by(37) {
        twins.delete(&t, &key(i));
        twins.assert_equal(i);
    }
    twins.assert_equal_files("end");
}

#[test]
fn a_write_that_moves_no_entry_between_nodes_parses_none() {
    let files = Files::new("parses");
    let mut pg = Pager::open(files.path("t.kv"), 256).unwrap();
    let fixed = BTree::with_fixed_shape(0, 12, 0);
    let terms = BTree::new(1);
    let key = |i: u32| [be32(i), be32(1), be32(2)].concat();
    let term = |i: u32| format!("<http://ex/{i:07}>").into_bytes();
    // Every other key, so that the leaves have room after they split.
    for i in 0..6000u32 {
        fixed.insert(&mut pg, &key(2 * i), b"").unwrap();
        terms.insert(&mut pg, &term(2 * i), &be32(i)).unwrap();
    }
    let parsed = || NODES_PARSED.with(|n| n.get());
    // Replaced values and new keys, deletes and deletes of absent keys.
    let before = parsed();
    let pages = pg.page_count();
    for i in (5..11_000u32).step_by(200) {
        fixed.insert(&mut pg, &key(i), b"").unwrap();
        terms.insert(&mut pg, &term(i), &be32(i)).unwrap();
        terms.insert(&mut pg, &term(i), b"other").unwrap();
        for k in [i, i + 1, i] {
            fixed.delete(&mut pg, &key(k)).unwrap();
            terms.delete(&mut pg, &term(k)).unwrap();
        }
    }
    assert_eq!(pg.page_count(), pages, "no split");
    assert_eq!(parsed() - before, 0, "nodes parsed");
    // Three times as many keys: the leaves split. A split parses the leaf and
    // its parent, the other writes nothing.
    let before = parsed();
    for i in 0..12_000u32 {
        let k = [be32(i), be32(1), be32(3)].concat();
        fixed.insert(&mut pg, &k, b"").unwrap();
    }
    let splits = u64::from(pg.page_count() - pages);
    assert!(splits > 10, "{splits}");
    assert!(
        parsed() - before <= 3 * splits,
        "{} nodes parsed for {splits} splits",
        parsed() - before
    );
    // Along the keys, every leaf in turn falls below the bound and takes
    // entries of its neighbour one by one, without a parse, until the two
    // merge: that parses their parent and up to three leaves.
    let before = parsed();
    let leaves = u64::from(pg.page_count());
    let mut deletes = 0;
    for i in 0..12_000u32 {
        let k = [be32(i), be32(1), be32(3)].concat();
        assert!(fixed.delete(&mut pg, &k).unwrap());
        deletes += u64::from(fixed.delete(&mut pg, &key(i)).unwrap());
        deletes += 1;
    }
    assert!(deletes > 17_000, "{deletes}");
    assert!(
        parsed() - before <= 5 * leaves,
        "{} nodes parsed for {deletes} deletes from {leaves} pages",
        parsed() - before
    );
}

#[test]
fn an_edited_leaf_is_what_its_parsed_node_serializes_to_or_an_error() {
    let mut rng = Rng(0x5117_CE5D_1CE5);
    let (mut edited, mut refused) = (0, 0);
    for round in 0..6000 {
        let mut node = super::tests::random_node(&mut rng);
        node.is_leaf = true;
        node.children.clear();
        // Some of one size (binary-searched), some not.
        let uniform = rng.below(2) == 0;
        node.vals = node.keys.iter().map(|_| b"id".to_vec()).collect();
        if uniform {
            node.keys.iter_mut().for_each(|k| k.resize(9, 7));
            node.keys.sort();
            node.keys.dedup();
            node.vals.truncate(node.keys.len());
        } else {
            for v in &mut node.vals {
                let n = rng.below(9);
                *v = rng.bytes(n);
            }
        }
        while node.size() > PAGE_SIZE {
            node.keys.pop();
            node.vals.pop();
        }
        let mut page = node.serialize();
        // Bytes behind the entries that no write of ours would leave, and
        // damage in the lengths.
        for b in &mut page[node.size()..] {
            *b = rng.below(3) as u8;
        }
        for _ in 0..rng.below(3) * rng.below(3) {
            let at = [5 + rng.below(4), 7 + rng.below(node.size())][rng.below(2)];
            if at < PAGE_SIZE {
                page[at] = rng.next() as u8;
            }
        }
        let key = match rng.below(3) {
            0 if !node.keys.is_empty() => node.keys[rng.below(node.keys.len())].clone(),
            1 => rng.bytes(9),
            _ => {
                let n = rng.below(24);
                rng.bytes(n)
            }
        };
        let slot = NodeView::new(&page).unwrap().slot(&key);
        let Ok(mut want) = Node::parse(&page) else {
            assert!(slot.is_err(), "round {round}: a malformed leaf");
            refused += 1;
            continue;
        };
        let slot = slot.unwrap();
        assert_eq!(slot.used, want.size(), "round {round}");
        // Damage may leave keys out of order; where a key goes then depends
        // on the search and does not matter.
        if !want.keys.is_sorted() {
            continue;
        }
        let at = want.keys.partition_point(|k| k < &key);
        let held = want.keys.get(at) == Some(&key);
        if want.keys.windows(2).any(|w| w[0] == w[1]) {
            continue;
        }
        assert_eq!(slot.occupied(), held, "round {round}");
        let n = rng.below(12);
        let entry = (rng.below(2) == 0).then(|| rng.bytes(n));
        if held {
            want.keys.remove(at);
            want.vals.remove(at);
        }
        if let Some(val) = &entry {
            want.keys.insert(at, key.clone());
            want.vals.insert(at, val.clone());
        }
        let used = slot.used_with(entry.as_ref().map_or(0, |v| leaf_entry_len(&key, v)));
        assert_eq!(used, want.size(), "round {round}");
        if used <= PAGE_SIZE {
            splice_entry(&mut page, slot, entry.as_ref().map(|v| (&key[..], &v[..])));
            assert!(page == want.serialize(), "round {round}");
            edited += 1;
        }
    }
    assert!(edited > 2000 && refused > 300, "{edited}, {refused}");
}

#[test]
fn writes_to_a_damaged_tree_are_errors_not_panics() {
    let files = Files::new("damaged");
    let whole = files.path("whole.kv");
    let fixed = BTree::with_fixed_shape(0, 12, 0);
    let terms = BTree::new(1);
    let key = |i: usize| [be32(i as u32 / 9), be32(i as u32 % 9), be32(5)].concat();
    let term = |i: usize| format!("<http://ex/{}{i}>", "y".repeat(i % 50)).into_bytes();
    let (n, pages) = {
        let mut pg = Pager::open(&whole, 256).unwrap();
        let n = 6000;
        for i in 0..n {
            fixed.insert(&mut pg, &key(i), b"").unwrap();
            terms.insert(&mut pg, &term(i), &be32(i as u32)).unwrap();
        }
        pg.flush().unwrap();
        (n, pg.page_count() as usize)
    };
    let whole = std::fs::read(&whole).unwrap();
    let mut rng = Rng(0xDA_4A6E);
    let (mut good, mut bad) = (0, 0);
    for round in 0..250 {
        // A few bytes of a few nodes: headers, lengths, keys, children (which
        // may then name any page of the file, one above them included).
        let mut bytes = whole.clone();
        for _ in 0..1 + rng.below(12) {
            let page = &mut bytes[(1 + rng.below(pages - 1)) * PAGE_SIZE..][..PAGE_SIZE];
            let count = u16_in(page, 5);
            match rng.below(4) {
                0 => page[rng.below(7)] = rng.next() as u8,
                1 => page[7 + rng.below(PAGE_SIZE - 7)] = rng.next() as u8,
                2 => page[1..5].copy_from_slice(&(rng.below(pages) as u32).to_le_bytes()),
                _ if page[0] == 0 => {
                    let at = 7 + rng.below(count) * 18 + 14;
                    if at + 4 <= PAGE_SIZE {
                        page[at..at + 4].copy_from_slice(&(rng.below(pages) as u32).to_le_bytes());
                    }
                }
                _ => page[7 + rng.below(count) * 16] = rng.next() as u8,
            }
        }
        let path = files.path(&format!("{round}.kv"));
        std::fs::write(&path, &bytes).unwrap();
        let mut pg = Pager::open(&path, 256).unwrap();
        // Runs of neighbours, so that leaves split and merge.
        for _ in 0..12 {
            let from = rng.below(n);
            let insert = rng.below(2) == 0;
            let apart = [1, 1, 7][rng.below(3)];
            for i in from..from + 1 + rng.below(400) {
                let i = i * apart % n;
                let wrote = match (insert, i % 2) {
                    (true, 0) => fixed.insert(&mut pg, &key(i + n), b"").is_ok(),
                    (true, _) => terms.insert(&mut pg, &term(i + n), b"v").is_ok(),
                    (false, 0) => fixed.delete(&mut pg, &key(i)).is_ok(),
                    (false, _) => terms.delete(&mut pg, &term(i)).is_ok(),
                };
                *(if wrote { &mut good } else { &mut bad }) += 1;
            }
        }
        drop(pg);
        std::fs::remove_file(&path).unwrap();
    }
    assert!(good > 10_000 && bad > 1000, "{good}, {bad}");
    // A child that leads back to its own node: the descent ends.
    let path = files.path("cycle.kv");
    std::fs::write(&path, &whole).unwrap();
    let mut pg = Pager::open(&path, 256).unwrap();
    for t in [&fixed, &terms] {
        let root = t.root(&pg);
        let mut node = read_node(&pg, root).unwrap();
        node.link = root;
        node.children.fill(root);
        write_node(&mut pg, root, &node).unwrap();
        for k in [key(3), term(3)] {
            if t.shape.is_none() || k.len() == 12 {
                let e = t.insert(&mut pg, &k, b"").unwrap_err();
                assert!(e.to_string().contains("depth limit"), "{e}");
            }
            let e = t.delete(&mut pg, &k).unwrap_err();
            assert!(e.to_string().contains("depth limit"), "{e}");
        }
    }
}
