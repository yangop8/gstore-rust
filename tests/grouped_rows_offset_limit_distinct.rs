//! OFFSET, LIMIT and DISTINCT over the group rows of an aggregate query
//! (`eval_aggregation` in `src/query/engine.rs`). Without DISTINCT, the
//! group rows are cut to OFFSET + LIMIT after ORDER BY and before they are
//! projected (a group row gives one projected row, so the rows the
//! modifiers then keep are the same); with DISTINCT every group row is
//! projected first, since which rows are duplicates depends on all of them.
//!
//! Every query must give the rows of the same query without its DISTINCT,
//! OFFSET and LIMIT, with those applied by the test (DISTINCT keeps a
//! row's first occurrence, then OFFSET, then LIMIT) — in order, on the
//! in-memory store and on the on-disk store in Stream mode, under the
//! default executor options and [`TopKOptions::NONE`]. The groups' order
//! has ties (many groups of one solution) and duplicates after projection,
//! so a cut before DISTINCT, or a cut before ORDER BY, gives other rows.
//! COUNT and SUM over a sub-SELECT of the best groups are also checked
//! against the generator's counts.

mod common;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use common::tmp::TempDir;
use gstore::query::TopKOptions;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// Subjects (`?m`).
const N: usize = 3_000;
/// The distinct `:genre` values.
const GENRES: usize = 7;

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

/// N-Triples of N subjects `<m_i>`, each with one to four skewed `:actor`
/// edges (the product of two uniform draws: a few prolific objects, a long
/// tail of objects with one subject), one `:genre` of [`GENRES`] and one
/// integer `:score`; and each actor's number of subjects (0: no actor).
fn generate() -> (String, Vec<u64>) {
    let mut rng = Rng(0xA66_5EED);
    let mut nt = String::with_capacity(N * 200);
    let mut actors = vec![0u64; N];
    for i in 0..N {
        let m = format!("<http://ex/m{i}>");
        let mut seen: Vec<usize> = Vec::new();
        for _ in 0..1 + rng.below(4) {
            let a = rng.below(N) * rng.below(N) / N;
            if !seen.contains(&a) {
                seen.push(a);
                actors[a] += 1;
                writeln!(nt, "{m} <http://ex/actor> <http://ex/a{a}> .").unwrap();
            }
        }
        writeln!(
            nt,
            "{m} <http://ex/genre> <http://ex/g{}> .",
            rng.below(GENRES)
        )
        .unwrap();
        writeln!(
            nt,
            "{m} <http://ex/score> \"{}\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
            rng.below(50)
        )
        .unwrap();
    }
    (nt, actors)
}

/// An aggregate query without its solution modifiers: `SELECT [DISTINCT]
/// {select} {rest} [OFFSET o] [LIMIT l] {values}`.
struct Shape {
    name: &'static str,
    select: &'static str,
    rest: &'static str,
    values: &'static str,
}

const SHAPES: &[Shape] = &[
    // Many groups, ordered by count then key (a total order).
    Shape {
        name: "top-actors",
        select: "?a (COUNT(?m) AS ?c)",
        rest: "WHERE { ?m <http://ex/actor> ?a } GROUP BY ?a ORDER BY DESC(?c) ?a",
        values: "",
    },
    // Only the count projected, ascending: the first groups tie (one
    // subject each) and their projected rows are equal.
    Shape {
        name: "counts-ascending",
        select: "(COUNT(?m) AS ?c)",
        rest: "WHERE { ?m <http://ex/actor> ?a } GROUP BY ?a ORDER BY ?c",
        values: "",
    },
    // No ORDER BY: the groups in the order of their first solutions.
    Shape {
        name: "genres-unordered",
        select: "?g (COUNT(?m) AS ?c) (SUM(?s) AS ?t)",
        rest: "WHERE { ?m <http://ex/genre> ?g . ?m <http://ex/score> ?s } GROUP BY ?g",
        values: "",
    },
    // HAVING drops groups before the cut.
    Shape {
        name: "having",
        select: "?a (COUNT(?m) AS ?c)",
        rest: "WHERE { ?m <http://ex/actor> ?a } GROUP BY ?a HAVING (COUNT(?m) > 1) \
               ORDER BY ?a",
        values: "",
    },
    // A trailing VALUES block: a group row joins none, one or two of its
    // rows.
    Shape {
        name: "trailing-values",
        select: "?g (COUNT(?m) AS ?c) ?tag",
        rest: "WHERE { ?m <http://ex/genre> ?g } GROUP BY ?g ORDER BY DESC(?c) ?g",
        values: " VALUES (?g ?tag) { (<http://ex/g1> \"x\") (<http://ex/g1> \"y\") \
                 (UNDEF \"z\") }",
    },
    // Every projected row equal.
    Shape {
        name: "constant-projection",
        select: "(COUNT(?m) * 0 AS ?z)",
        rest: "WHERE { ?m <http://ex/actor> ?a } GROUP BY ?a ORDER BY DESC(COUNT(?m))",
        values: "",
    },
    // One group (no GROUP BY).
    Shape {
        name: "one-group",
        select: "(COUNT(*) AS ?n) (MAX(?s) AS ?mx)",
        rest: "WHERE { ?m <http://ex/score> ?s }",
        values: "",
    },
    // A GROUP BY expression, ordered by its alias.
    Shape {
        name: "expression-key",
        select: "?k (COUNT(?m) AS ?c)",
        rest: "WHERE { ?m <http://ex/score> ?s } GROUP BY (FLOOR(?s / 10) AS ?k) ORDER BY DESC(?k)",
        values: "",
    },
];

/// `(DISTINCT, OFFSET, LIMIT)`; `many` stands for more rows than any
/// shape has.
fn modifiers(many: usize) -> Vec<(bool, Option<usize>, Option<usize>)> {
    let mut out = Vec::new();
    for distinct in [false, true] {
        for (offset, limit) in [
            (None, Some(0)),
            (None, Some(1)),
            (None, Some(3)),
            (None, Some(10)),
            (Some(1), Some(2)),
            (Some(5), Some(10)),
            (Some(7), None),
            (Some(many), Some(3)),
            (None, Some(many)),
            (None, None),
        ] {
            out.push((distinct, offset, limit));
        }
    }
    out
}

fn query(shape: &Shape, distinct: bool, offset: Option<usize>, limit: Option<usize>) -> String {
    let mut q = format!(
        "SELECT {}{} {}",
        if distinct { "DISTINCT " } else { "" },
        shape.select,
        shape.rest
    );
    if let Some(o) = offset {
        write!(q, " OFFSET {o}").unwrap();
    }
    if let Some(l) = limit {
        write!(q, " LIMIT {l}").unwrap();
    }
    q.push_str(shape.values);
    q
}

type Rows = Vec<Vec<Option<String>>>;

fn rows(db: &mut Database, options: TopKOptions, q: &str) -> Rows {
    db.set_topk_options(options);
    match db.query(q) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        other => panic!("{q}: {other:?}"),
    }
}

/// `all` (the rows without modifiers) with DISTINCT, OFFSET and LIMIT
/// applied as SPARQL applies them.
fn modified(all: &Rows, distinct: bool, offset: Option<usize>, limit: Option<usize>) -> Rows {
    let mut seen = HashSet::new();
    all.iter()
        .filter(|r| !distinct || seen.insert((*r).clone()))
        .skip(offset.unwrap_or(0))
        .take(limit.unwrap_or(usize::MAX))
        .cloned()
        .collect()
}

fn open(layout: &str, data: &Path, scratch: &Path) -> Database {
    let mut db = match layout {
        "memory" => Database::build_from_files("grouped", &[data]).unwrap(),
        _ => {
            let dir = scratch.join("disk");
            Database::build_disk(&dir, &[data]).unwrap();
            Database::open_with(
                &dir,
                &OpenOptions::new().with_disk_query_mode(DiskQueryMode::Stream),
            )
            .unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

#[test]
fn offset_limit_and_distinct_over_group_rows_keep_the_full_projections_rows() {
    let (nt, actors) = generate();
    let groups = actors.iter().filter(|&&c| c > 0).count();
    let scratch = TempDir::new("grouped_modifiers");
    let file = scratch.path().join("data.nt");
    std::fs::write(&file, nt).unwrap();
    for layout in ["memory", "disk/stream"] {
        let mut db = open(layout, &file, scratch.path());
        for shape in SHAPES {
            let all = rows(&mut db, TopKOptions::NONE, &query(shape, false, None, None));
            assert!(!all.is_empty(), "{layout} {}: no rows", shape.name);
            // The shapes the test relies on have the ties and duplicates it
            // names.
            match shape.name {
                "top-actors" => assert_eq!(all.len(), groups),
                "counts-ascending" | "constant-projection" => {
                    assert!(modified(&all, true, None, None).len() < all.len() / 2)
                }
                _ => {}
            }
            for (distinct, offset, limit) in modifiers(groups + 10) {
                let q = query(shape, distinct, offset, limit);
                let want = modified(&all, distinct, offset, limit);
                for options in [TopKOptions::ALL, TopKOptions::NONE] {
                    assert_eq!(
                        rows(&mut db, options, &q),
                        want,
                        "{layout} {} ({options:?}): {q}",
                        shape.name
                    );
                }
            }
        }
    }
}

/// `COUNT` and `SUM` over a sub-SELECT's best groups (a grouped top-k):
/// the cut group rows are the ones its outer aggregate sees.
#[test]
fn a_sub_select_of_the_best_groups_counts_the_generators_groups() {
    let (nt, actors) = generate();
    let mut counts: Vec<u64> = actors.into_iter().filter(|&c| c > 0).collect();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    let groups = counts.len();
    let scratch = TempDir::new("grouped_top");
    let file = scratch.path().join("data.nt");
    std::fs::write(&file, nt).unwrap();
    for layout in ["memory", "disk/stream"] {
        let mut db = open(layout, &file, scratch.path());
        for (offset, limit) in [(0, 1), (0, groups / 3), (17, groups / 4), (groups - 5, 100)] {
            let q = format!(
                "SELECT (COUNT(*) AS ?n) (SUM(?c) AS ?s) WHERE {{ \
                 SELECT ?a (COUNT(?m) AS ?c) WHERE {{ ?m <http://ex/actor> ?a }} \
                 GROUP BY ?a ORDER BY DESC(?c) ?a OFFSET {offset} LIMIT {limit} }}"
            );
            let kept = &counts[offset..(offset + limit).min(groups)];
            let int = |n: u64| {
                Some(format!(
                    "\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
                ))
            };
            let want = vec![vec![int(kept.len() as u64), int(kept.iter().sum())]];
            for options in [TopKOptions::ALL, TopKOptions::NONE] {
                assert_eq!(
                    rows(&mut db, options, &q),
                    want,
                    "{layout} ({options:?}): {q}"
                );
            }
        }
    }
}
