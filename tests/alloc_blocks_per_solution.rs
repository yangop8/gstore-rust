//! Allocation guard (K.9): how many small heap blocks the big query shapes
//! hold per solution, counted by the test binary's allocator
//! (`tests/common/alloc_counter.rs`), on synthetic data.
//!
//! A query that keeps one small block per solution (a row, an index key,
//! a sort key) for the length of an operator leaves glibc, once it frees
//! them between blocks that survive the query, with hundreds of thousands
//! of free chunks that a later, small request pays for: case A of K.9 (a
//! fastbin consolidation of 100 ms in one `realloc`) and case B (an
//! unsorted-list backlog). These counts are the same on every machine, to
//! a few blocks (on the disk Stream layout they vary by a few between runs
//! of the same binary: keep a few hundred blocks of slack on its lines),
//! so the guard bounds them instead of the stall's time — and the terms a
//! query adds to an out-of-core dictionary's term cache, which outlive it
//! (a block each: case B's survivors):
//!
//! * (a) `COUNT(*)` over a big OPTIONAL, streamed and materialized
//!   (`TopKOptions::NONE`): the right side indexed in a `RowIndex` (its
//!   FILTER, always true, keeps the count from being read off the lists of
//!   the two predicates, without a solution);
//! * (b) `COUNT` / `SUM` over a sub-SELECT grouping many keys, ordered by
//!   the count and cut to 40 % of the groups (the sort path, not the heap),
//!   with the solutions grouped and with the groups read from an index;
//! * (c) a histogram: `GROUP BY` over few groups, ordered by the count, the
//!   solutions grouped;
//! * (d) `COUNT(DISTINCT *)` over the OPTIONAL of (a): the solutions and
//!   the set of the distinct ones;
//! * (e) a grouping whose group rows are wider than an inline row (one
//!   per subject, two aggregates under aliases: seven slots);
//!
//! each on the in-memory store and on the on-disk store in Stream and in
//! Materialize mode, against answers computed from the generator. The
//! bounds started at the values of the code before the K.9 changes, and
//! each change tightens the lines it improves; the table in [`bound`]
//! records both.
//!
//! Every measured query runs on the test's thread (the counters are per
//! thread), first in its layout's fixed order, its query cache off. A
//! floor on the bytes each case allocates checks that its work ran there:
//! evaluated on another thread, it would leave the counters only the
//! parse and the result, and every bound would pass with nothing measured.

#[path = "common/alloc_counter.rs"]
mod alloc_counter;
mod common;

use std::fmt::Write as _;
use std::path::Path;

use alloc_counter::{blocks_during, BlockStats};
use common::tmp::TempDir;
use gstore::query::TopKOptions;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// Subjects (`?m`): each has one `:p`.
const N: usize = 20_000;
/// The distinct `:genre` values.
const GENRES: usize = 24;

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

/// The generated data and the answers the queries must give.
struct Data {
    /// N-Triples.
    nt: String,
    /// `:r` triples: the OPTIONAL's right rows (R).
    right_rows: usize,
    /// `:actor` triples: the rows (b) groups (E).
    actor_edges: usize,
    /// Distinct `:actor` objects: the groups of (b) (G).
    groups: usize,
    /// `:genre` triples: the rows (c) groups (H).
    genre_edges: usize,
    /// The solutions of `?m :genre ?g . ?m :actor ?a`: the rows (e) groups
    /// (J; its groups are the N subjects).
    genre_actor_rows: usize,
    /// (a): the solutions of `?m :p ?d OPTIONAL { ?m :r ?x }`.
    optional_count: u64,
    /// (b): the groups kept (40 % of G) and the sum of their counts.
    top_k: usize,
    top_sum: u64,
    /// (c): `(genre IRI, subjects)`, by count descending, then IRI.
    histogram: Vec<(String, u64)>,
}

/// N subjects `<m_i>`, each with one `:p` (many subjects per object); 45 %
/// with a `:r` (one in eight of those with two); one to five skewed
/// `:actor` edges (the product of two uniform draws: a few prolific
/// objects, a long tail); one or two `:genre`s out of [`GENRES`].
fn generate() -> Data {
    let mut rng = Rng(0x5EED);
    let mut nt = String::with_capacity(N * 200);
    let mut right_rows = 0;
    let mut optional_count = 0u64;
    let mut actor_counts = vec![0u64; N];
    let mut genre_counts = [0u64; GENRES];
    let (mut actor_edges, mut genre_edges, mut genre_actor_rows) = (0, 0, 0);
    for i in 0..N {
        let m = format!("<http://ex/m{i}>");
        writeln!(nt, "{m} <http://ex/p> <http://ex/d{}> .", rng.below(N / 8)).unwrap();
        let mut rs = 0;
        if rng.below(100) < 45 {
            rs = if rng.below(8) == 0 { 2 } else { 1 };
            for x in 0..rs {
                writeln!(nt, "{m} <http://ex/r> <http://ex/x{x}> .").unwrap();
            }
        }
        right_rows += rs;
        optional_count += rs.max(1) as u64;
        let mut seen: Vec<usize> = Vec::new();
        for _ in 0..1 + rng.below(5) {
            let a = rng.below(N) * rng.below(N) / N;
            if !seen.contains(&a) {
                seen.push(a);
                actor_counts[a] += 1;
                actor_edges += 1;
                writeln!(nt, "{m} <http://ex/actor> <http://ex/a{a}> .").unwrap();
            }
        }
        let g = rng.below(GENRES);
        let mut genres = vec![g];
        if i % 2 == 1 {
            genres.push((g + 1 + rng.below(GENRES - 1)) % GENRES);
        }
        genre_actor_rows += genres.len() * seen.len();
        for g in genres {
            genre_counts[g] += 1;
            genre_edges += 1;
            writeln!(nt, "{m} <http://ex/genre> <http://ex/g{g:02}> .").unwrap();
        }
    }
    let mut counts: Vec<u64> = actor_counts.into_iter().filter(|&c| c > 0).collect();
    let groups = counts.len();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    let top_k = groups * 2 / 5;
    let top_sum = counts[..top_k].iter().sum();
    let mut histogram: Vec<(String, u64)> = genre_counts
        .iter()
        .enumerate()
        .map(|(g, &c)| (format!("<http://ex/g{g:02}>"), c))
        .collect();
    histogram.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Data {
        nt,
        right_rows,
        actor_edges,
        groups,
        genre_edges,
        genre_actor_rows,
        optional_count,
        top_k,
        top_sum,
        histogram,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Memory,
    DiskStream,
    DiskMaterialize,
}

/// The database of `layout` over `data` (built under `scratch`), its query
/// cache off.
fn open_layout(layout: Layout, data: &Path, scratch: &Path) -> Database {
    let mut db = match layout {
        Layout::Memory => Database::build_from_files("blocks", &[data]).unwrap(),
        Layout::DiskStream | Layout::DiskMaterialize => {
            let mode = if layout == Layout::DiskStream {
                DiskQueryMode::Stream
            } else {
                DiskQueryMode::Materialize
            };
            let dir = scratch.join(format!("{layout:?}"));
            Database::build_disk(&dir, &[data]).unwrap();
            Database::open_with(&dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// The measured cases, in the order each layout runs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    /// (a), the default (streaming) executor.
    OptionalStreamed,
    /// (a), `TopKOptions::NONE`: the materializing `eval_left_join`.
    OptionalMaterialized,
    /// (b), the solutions grouped.
    TopGroups,
    /// (b), the groups read from an index.
    IndexedTopGroups,
    /// (c), the solutions grouped.
    Histogram,
    /// (d).
    DistinctStar,
    /// (e).
    WideGroups,
}

const CASES: [Case; 7] = [
    Case::OptionalStreamed,
    Case::OptionalMaterialized,
    Case::TopGroups,
    Case::IndexedTopGroups,
    Case::Histogram,
    Case::DistinctStar,
    Case::WideGroups,
];

impl Case {
    fn query(self, data: &Data) -> String {
        match self {
            Case::OptionalStreamed | Case::OptionalMaterialized => {
                "SELECT (COUNT(*) AS ?c) WHERE { ?m <http://ex/p> ?d \
                 OPTIONAL { ?m <http://ex/r> ?x FILTER(BOUND(?x)) } }"
                    .to_string()
            }
            Case::TopGroups | Case::IndexedTopGroups => format!(
                "SELECT (COUNT(*) AS ?n) (SUM(?c) AS ?s) WHERE {{ \
                 SELECT ?a (COUNT(?m) AS ?c) WHERE {{ ?m <http://ex/actor> ?a }} \
                 GROUP BY ?a ORDER BY DESC(?c) ?a LIMIT {} }}",
                data.top_k
            ),
            Case::Histogram => "SELECT ?g (COUNT(?m) AS ?c) WHERE { ?m <http://ex/genre> ?g } \
                                GROUP BY ?g ORDER BY DESC(?c) ?g"
                .to_string(),
            // Not a count-only query (COUNT(DISTINCT *) needs the
            // solutions): grouped as one group.
            Case::DistinctStar => "SELECT (COUNT(DISTINCT *) AS ?n) WHERE { ?m <http://ex/p> ?d \
                                   OPTIONAL { ?m <http://ex/r> ?x } }"
                .to_string(),
            // The inner group row: the three WHERE variables, a hidden
            // column per aggregate and a column per alias.
            Case::WideGroups => "SELECT (COUNT(*) AS ?k) (SUM(?c) AS ?s) WHERE { \
                                 SELECT ?m (COUNT(?g) AS ?c) (COUNT(?a) AS ?n) WHERE { \
                                 ?m <http://ex/genre> ?g . ?m <http://ex/actor> ?a } GROUP BY ?m }"
                .to_string(),
        }
    }

    fn options(self) -> TopKOptions {
        match self {
            Case::OptionalMaterialized => TopKOptions::NONE,
            // Both group one pattern: without early termination by its
            // solutions, not from an index.
            Case::TopGroups | Case::Histogram => TopKOptions {
                early_termination: false,
                ..TopKOptions::ALL
            },
            _ => TopKOptions::ALL,
        }
    }

    /// Panics unless `rows` are the answer the generator computed.
    fn check(self, data: &Data, rows: &[Vec<Option<String>>], layout: Layout) {
        let int = |cell: &Option<String>| -> u64 {
            let text = cell
                .as_deref()
                .unwrap_or_else(|| panic!("{layout:?} {self:?}: unbound"));
            text.strip_prefix('"')
                .and_then(|t| t.split_once('"'))
                .and_then(|(n, _)| n.parse().ok())
                .unwrap_or_else(|| panic!("{layout:?} {self:?}: not an integer: {text}"))
        };
        match self {
            // Every solution of the OPTIONAL is distinct (a subject has
            // one `:p`, its `:r` objects differ).
            Case::OptionalStreamed | Case::OptionalMaterialized | Case::DistinctStar => {
                assert_eq!(rows.len(), 1, "{layout:?} {self:?}");
                assert_eq!(int(&rows[0][0]), data.optional_count, "{layout:?} {self:?}");
            }
            Case::WideGroups => {
                assert_eq!(rows.len(), 1, "{layout:?} {self:?}");
                assert_eq!(int(&rows[0][0]), N as u64, "{layout:?} {self:?}");
                assert_eq!(
                    int(&rows[0][1]),
                    data.genre_actor_rows as u64,
                    "{layout:?} {self:?}"
                );
            }
            Case::TopGroups | Case::IndexedTopGroups => {
                assert_eq!(rows.len(), 1, "{layout:?} {self:?}");
                assert_eq!(int(&rows[0][0]), data.top_k as u64, "{layout:?} {self:?}");
                assert_eq!(int(&rows[0][1]), data.top_sum, "{layout:?} {self:?}");
            }
            Case::Histogram => {
                let got: Vec<(String, u64)> = rows
                    .iter()
                    .map(|r| (r[0].clone().unwrap_or_default(), int(&r[1])))
                    .collect();
                assert_eq!(got, data.histogram, "{layout:?} {self:?}");
            }
        }
    }
}

/// The most small blocks a case may hold at once beyond what the thread
/// held before and free again by its end (`small_peak_extra` −
/// `small_left`: what glibc's free lists receive), and keep after it
/// (`small_left`); the most terms it may add to the dictionary's term
/// cache (on the disk Stream layout: an in-memory dictionary has no cache
/// and reports a constant).
struct Bound {
    freed: isize,
    left: isize,
    cached: isize,
}

/// The bounds. The data's sizes: N = 20,000 subjects, R = 10,085 right
/// rows of (a), E = 60,389 rows and G = 15,057 groups of (b) (k = 6,022
/// kept), H = 30,000 rows of (c), J = 90,391 rows of (e) (in N groups).
/// Next to each line: the values measured on the code before the K.9
/// changes ("head": memory / disk Stream / disk Materialize where they
/// differ; a range where a layout's count varies between runs) and after
/// each change that tightened it — until rows were kept inline, the bound
/// was on `small_peak_extra` alone (the kept blocks, a few dozen to 150
/// but G on Stream for (b) at head, counted in it). (d) and (e) came after
/// the inline rows, measured from there. A bound has about 2,000 blocks of
/// slack for what is not per solution (the parse, the plan, the result),
/// and about 100 cached terms; N / 16 is far below every count of rows a
/// case holds (R, N, E, H, J), so a block per row, or per right key, fails
/// it.
fn bound(case: Case) -> Bound {
    let few = (N / 16 + 2000) as isize;
    // Kept after a query: its result, and on the disk Stream layout the
    // terms its decodes added to the dictionary's cache, which hold a
    // block each (head: at most 75 in memory and about 120 to 130 on
    // Stream, but G + 68 to G + 72 for (b) on Stream, which decoded every
    // group's key into the cache).
    let left = 2000;
    match case {
        // (a) streamed: the R right rows, one block each. Head 28,099 /
        // 28,104-28,106 / 28,100 (2.8 R: also two blocks per right key in
        // the RowIndex, the key's values and its rows; bound 3 R + 2,000).
        // RowIndex chains (inline keys, one `next` array): 10,135 / 10,142
        // / 10,136 (R + 50; bound 1.2 R + 2,000). Inline rows (the right
        // rows in the operand's buffer): 48 / 55 / 49 held at the peak, 43
        // / 40 / 43 of them freed; bound N / 16 + 2,000 freed. No term
        // decoded (none cached, head and S2).
        Case::OptionalStreamed => Bound {
            freed: few,
            left,
            cached: 100,
        },
        // (a) materialized: also the N left rows and the joined rows (N,
        // and one more per second `:r`). Head 69,191 (2 N + 2.9 R; bound
        // 2 N + 3 R + 2,000). RowIndex chains: 51,224 (2 N + 1.1 R; bound
        // 2 N + 1.2 R + 2,000). Inline rows: 59 held, 54 freed; bound
        // N / 16 + 2,000 freed.
        Case::OptionalMaterialized => Bound {
            freed: few,
            left,
            cached: 100,
        },
        // (b): the E rows of the inner pattern, then a group row and a sort
        // key per group. Head 90,702 / 120,873-120,879 / 90,702 (E + 2.0 G
        // / E + 4.0 G / E + 2.0 G; bounds E + 2 G + 2,000 and, on Stream,
        // E + 4 G + 2,000): on Stream the sort decoded each group's key
        // into the dictionary's term cache and the query's id memo, two
        // more blocks per group; kept 7 / 15,125-15,129 / 7 (bounds 2,000
        // and G + 2,000 on Stream), 15,057 terms (G) cached on Stream. A
        // sort of 4,096 rows or more decodes without caching (S2): Stream
        // 90,755-90,767 (E + 2 G + 252 to 264, about 60 more than in
        // memory), kept 62-74, no term cached; one bound for every layout
        // (E + 2 G + 2,000), and at most 1 % of G terms cached. Inline
        // rows (the E rows and the G group rows): 15,256 / 15,317-15,319 /
        // 15,256 held, 15,249 / 15,247 / 15,249 freed (G + 190), kept 7 /
        // 70-72 / 7: one block per group stays, the sort key's text while
        // the group rows are sorted (one string per distinct ?a), then
        // the group's projected row; bound G + 2,000 freed. Projected
        // rows inline, and only the first OFFSET + LIMIT group rows
        // projected (S4): the same peak, the sort keys' strings (15,256 /
        // 15,315-15,319 / 15,256 held, 15,249 / 15,247 / 15,249 freed),
        // G fewer allocations (76,011 / 92,586-92,589 / 76,011, were
        // 91,070 / 107,644-107,649 / 91,070); same bound. Sort keys in one
        // buffer per key (`key_order`), not a string each: 204 / 265 / 204
        // held, 197 / 195 / 197 freed; bound N / 16 + 2,000 freed.
        Case::TopGroups => Bound {
            freed: few,
            left,
            cached: 100,
        },
        // (b) with the groups read from an index: no row per solution or
        // group, but for the k projected ones (inline). 209 held, 202 freed
        // on every layout; bound N / 16 + 2,000 freed.
        Case::IndexedTopGroups => Bound {
            freed: few,
            left,
            cached: 100,
        },
        // (c): the H rows of the pattern. Head 30,195 / 30,265-30,273 /
        // 30,195; on Stream its result's 24 terms (GENRES) cached. Since
        // (b) caches nothing (S2): Stream 30,291-30,298, kept 147-154 (the
        // term cache's shards, still empty, allocate their first tables
        // here); bound H + 2,000. Inline rows: 211 / 310 / 211 held, 136 /
        // 161 / 136 freed, kept 75 / 149 / 75; bound N / 16 + 2,000 freed.
        // Projected rows inline (S4): 187 / 284-288 / 187 held, 112 / 137
        // / 112 freed.
        Case::Histogram => Bound {
            freed: few,
            left,
            cached: (GENRES + 100) as isize,
        },
        // (d): the solutions of (a) (inline, in one buffer) and the set of
        // the distinct ones. With a set of `Vec` keys, one block per
        // distinct solution: 21,160 held, 21,155 freed (every layout). A
        // set of rows (inline): 59 held, 54 freed; bound N / 16 + 2,000
        // freed.
        Case::DistinctStar => Bound {
            freed: few,
            left,
            cached: 100,
        },
        // (e): the J rows of the inner pattern (inline), then a group row
        // per subject: three WHERE variables, a hidden column per
        // aggregate and a column per alias, seven slots, so in a `Vec`
        // (src/query/row.rs): a block per group, as a group row cost
        // before rows were inline. 20,116 held, 20,109 / 20,107 / 20,109
        // freed (N + 107 to 109), kept 7 / 9 / 7; bound N + 2,000 freed.
        // Its projected rows (three slots) are inline: a block each would
        // double the peak (40,114 held).
        Case::WideGroups => Bound {
            freed: (N + 2000) as isize,
            left,
            cached: 100,
        },
    }
}

/// The fewest bytes a case allocates if it runs on the measuring thread:
/// two `Option<u32>` slots per row it must hold at once (every such row
/// binds at least two variables), wherever the row is kept (a block of
/// its own or inline in its operator's buffer). (a) streamed holds the R
/// right rows, materialized also the N left rows; (b) the E rows and (c)
/// the H rows of their patterns; (b) read from an index the G groups, at
/// least an id and a count each. Run elsewhere, a case allocates only its
/// parse and its result here: a few kilobytes, below every floor.
fn floor(case: Case, data: &Data) -> usize {
    let rows = match case {
        Case::OptionalStreamed => data.right_rows,
        Case::OptionalMaterialized => N + data.right_rows,
        Case::TopGroups => data.actor_edges,
        Case::IndexedTopGroups => data.groups / 2,
        Case::Histogram => data.genre_edges,
        Case::DistinctStar => data.optional_count as usize,
        Case::WideGroups => data.genre_actor_rows,
    };
    rows * 2 * std::mem::size_of::<Option<u32>>()
}

/// Run every case on `layout`: answers first, then the floors, then the
/// bounds (all the measurements are printed before one fails).
fn guard(layout: Layout) {
    let data = generate();
    let scratch = TempDir::new("alloc_blocks");
    let file = scratch.path().join("data.nt");
    std::fs::write(&file, &data.nt).unwrap();
    let mut db = open_layout(layout, &file, scratch.path());
    let mut measured: Vec<(Case, BlockStats, isize)> = Vec::new();
    for case in CASES {
        let q = case.query(&data);
        db.set_topk_options(case.options());
        let before = db.dict().cache_stats().term_entries as isize;
        let (result, stats) = blocks_during(|| db.query(&q));
        let admitted = db.dict().cache_stats().term_entries as isize - before;
        match result {
            Ok(QueryResult::Select(rs)) => case.check(&data, &rs.rows, layout),
            other => panic!("{layout:?} {case:?}: {other:?}"),
        }
        measured.push((case, stats, admitted));
    }
    let mut report = format!(
        "{layout:?}: N {N}, R {}, E {}, G {}, k {}, H {}, J {}\n",
        data.right_rows,
        data.actor_edges,
        data.groups,
        data.top_k,
        data.genre_edges,
        data.genre_actor_rows
    );
    for (case, s, admitted) in &measured {
        writeln!(
            report,
            "  {case:?}: allocs {}, small_allocs {}, small_peak_extra {}, small_left {}, \
             bytes {}, terms cached {admitted}",
            s.allocs, s.small_allocs, s.small_peak_extra, s.small_left, s.bytes
        )
        .unwrap();
    }
    eprint!("{report}");
    for (case, s, _) in &measured {
        let least = floor(*case, &data);
        assert!(
            s.bytes >= least,
            "{layout:?} {case:?}: {} bytes allocated on the measuring thread, floor {least} \
             (did the query run elsewhere?)\n{report}",
            s.bytes
        );
    }
    for (case, s, admitted) in &measured {
        let b = bound(*case);
        let freed = s.small_peak_extra as isize - s.small_left;
        assert!(
            freed <= b.freed,
            "{layout:?} {case:?}: {} small blocks held at once, {freed} of them freed by \
             the end, bound {}\n{report}",
            s.small_peak_extra,
            b.freed
        );
        assert!(
            s.small_left <= b.left,
            "{layout:?} {case:?}: {} small blocks kept, bound {}\n{report}",
            s.small_left,
            b.left
        );
        assert!(
            *admitted <= b.cached,
            "{layout:?} {case:?}: {admitted} terms added to the dictionary's cache, bound {}\n\
             {report}",
            b.cached
        );
    }
}

#[test]
fn in_memory_small_blocks_stay_within_the_bounds() {
    guard(Layout::Memory);
}

#[test]
fn disk_stream_small_blocks_stay_within_the_bounds() {
    guard(Layout::DiskStream);
}

#[test]
fn disk_materialize_small_blocks_stay_within_the_bounds() {
    guard(Layout::DiskMaterialize);
}
