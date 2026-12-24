# r4-groups — a store keeps how many groups of each size a predicate has

## Changelog

- **`GROUP BY` one variable of `?s <p> ?o` puts the group sizes in order
  before the groups.** There may be a million groups, but few different
  counts. `HAVING`, the projected values and the `ORDER BY` keys that depend
  on the count are computed once per size, and only the groups of the sizes
  that `OFFSET + LIMIT` reaches are looked at any further; before, all of
  them were ordered. When the first key is the count itself, `HAVING` and the
  projections are not computed for the sizes after those shown either.
- **The sizes stay with the store.** For each predicate of 2,048 triples or
  more, and each side (`GROUP BY ?s`, `GROUP BY ?o`), the store keeps a
  summary of the groups: how many there are of each size, and up to 16,384 of
  the largest by name. The next query over the same groups counts nothing —
  another `LIMIT`, another `HAVING`, another way to order them, or the
  aggregates below — unless it shows groups the summary does not name. (In
  RocksDB, whose counters do not know which group comes first, the first query
  that orders by the count alone counts once more.) Valid until the predicate
  changes in the in-memory store, until anything changes in the on-disk one
  and in RocksDB. A Stream transaction that has changed something counts for
  itself and keeps nothing; in memory and in RocksDB the writes of an open
  transaction are in the store, so what its queries count is kept, and its
  rollback is a change like any other (in RocksDB its commit, too). Stores
  over shards keep nothing.
- **Aggregates over such counts come from the sizes**: the average, the
  maximum, the number of groups, or a histogram,
  `SELECT ?n (COUNT(*) AS ?k) { SELECT ?o (COUNT(*) AS ?n) { ?s <p> ?o }
  GROUP BY ?o } GROUP BY ?n`. One solution per size, counted as often as it
  has groups, instead of one per group. Taken are `COUNT`, `SUM`, `AVG`
  (`SUM` and `AVG` of integer expressions without `/`, and not `DISTINCT`),
  `MIN`, `MAX`, `GROUP BY`, `HAVING`, `ORDER BY`, and pure `FILTER`s next to
  the sub-`SELECT`, as long as nothing around it reads the variable it groups
  by, in a store of 2,048 triples or more. Not taken: `GROUP BY (expr AS ?x)`
  and `BIND`; a sub-`SELECT` with `OFFSET` or `LIMIT` that is ordered by
  something else than the count first, unless the query only asks how many
  rows it has.
- **What it is for.** The server's query result cache (on by default, 64 MiB)
  already answers the second run of the same *text* in 0.1 to 0.2 ms; the
  benchmark kit switches it off. Kept sizes help where that cache does not:
  another query over the same predicate, a result over the cache's entry
  limit, and, in memory, every query after a write to another predicate, which
  empties the result cache. The first query over a predicate after the server
  has started, or after the predicate has changed, still counts the groups.
- Answers and the order of rows are the same as before, with and without
  `ORDER BY`.
- Memory: at most 8 MiB of summaries per copy of the indexes, the ones asked
  for longest ago make room. A summary takes 8 bytes per named group and 16 to
  20 per size: about 130 KB when it names as many groups as it can, 1.3 MB at
  the very most. An in-memory server that publishes a snapshot after each
  write has up to three copies, which share the summaries of the predicates
  that have not changed since.
- API, additions only: provided method `TripleSource::group_counts` (counts
  each time unless a store overrides it) with the types `GroupCounts`,
  `SizeClass` and `GroupSide`; `EvalStats` fields `group_sizes`,
  `counted_groups` and `size_aggregates`. The rules are off with
  `TopKOptions::early_termination` off.
- New module `store::group_counts` (private; its types are re-exported from
  `store`).
- Tests: random queries of both kinds, each asked twice with everything kept,
  against the evaluation without the rules, in memory, on disk and in RocksDB,
  between random writes, commits and rollbacks, one predicate with more groups
  than a summary names; stores whose reads fail or whose second count differs
  from the first.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md`, the aggregation item of the query evaluation: groups of
  one pattern are chosen by their sizes first; the store keeps the sizes;
  aggregates over the counts from the sizes. The rules with their conditions
  are in the module docs of `src/query/index_agg.rs`, the summary and its
  bound in `src/store/group_counts.rs`.
- Where the docs list what a store holds in memory besides its indexes: 8 MiB
  at most per copy, not configurable.
- If the README or the benchmark page shows q11, x09, q13 or x05: these are
  runs with the result cache off; see "What it is for" above.

## Measured numbers

IMDb kit, `gserver` release builds of base (db0f11e) and branch by the same
compiler (1.89, `rocksdb`), base and branch alternating, query result cache
**off**. Other jobs kept the 4-vCPU machine loaded (load average 12 to 16), so
differences below 1.3x between single medians mean nothing. Best first run of
a server / warm median in ms, base → branch; every answer equal. The queries
of both tables ran on one server one after the other, so where the first run
on the branch is fast too, an earlier query had counted the same groups.

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| q11 | 115 / 113 → 78 / 0.28 | 166 / 104 → 99 / 0.34 | 102 / 76 → 56 / 0.21 | 190 / 134 → 139 / 0.23 |
| x09 | 249 / 271 → 0.9 / 0.68 | 218 / 257 → 2.7 / 0.66 | 221 / 184 → 0.8 / 0.37 | 516 / 458 → 0.8 / 0.47 |
| q13 | 15 / 12 → 11 / 0.32 | 15 / 13 → 16 / 0.42 | 17 / 7.9 → 4.5 / 0.18 | 0.86 / 0.20 → 0.74 / 0.19 |
| x05 | 5.6 / 5.7 → 4.9 / 0.50 | 8.6 / 4.8 → 9.6 / 0.55 | 5.3 / 6.7 → 9.9 / 0.31 | 0.83 / 0.39 → 0.60 / 0.31 |

Texts that are not in the kit, over the same groups:

| shape | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| q11 with a `HAVING` and another `LIMIT` | 59 / 70 → 0.25 / 0.25 | 46 / 54 → 0.41 / 0.36 | 88 / 77 → 0.24 / 0.18 | 93 / 95 → 0.24 / 0.19 |
| histogram of the counts | 181 / 204 → 0.93 / 0.64 | 189 / 187 → 1.2 / 0.81 | 207 / 220 → 0.82 / 0.43 | 422 / 428 → 0.71 / 0.53 |
| average and maximum of the counts | 483 / 495 → 0.93 / 0.75 | 420 / 348 → 1.2 / 0.71 | 344 / 365 → 0.85 / 0.38 | 675 / 681 → 0.85 / 0.45 |
| the ten subjects with the most | 71 / 48 → 23 / 0.38 | 268 / 47 → 254 / 0.36 | 101 / 41 → 23 / 0.22 | 411 / 410 → 381 / 0.22 |
| ten with the fewest | 100 / 120 → 81 / 87 | 116 / 126 → 64 / 69 | 91 / 94 → 63 / 71 | 327 / 310 → 267 / 270 |
| ten by the variable itself | 226 / 218 → 210 / 213 | 321 / 325 → 328 / 330 | 333 / 315 → 309 / 311 | 273 / 265 → 278 / 259 |
| any ten (`LIMIT` alone) | 58 / 67 → 64 / 73 | 89 / 57 → 93 / 54 | 62 / 69 → 78 / 72 | 284 / 283 → 366 / 273 |

- The last two still count every run. In memory, servers of base and branch
  in turn, the median of the servers' median CPU time per query: "any ten"
  50 → 49 ms (12 servers each; 37 to 53 on base, 46 to 54 on the branch), "by
  the variable" 179 → 179 ms (10 each; 162 to 226 and 157 to 246).
- With the result cache on (the default, 64 MiB), on the snapshot, q11, x09
  and the first two of the other texts: the first run of a text as above, any
  further one 0.12 to 0.15 ms on base and 0.13 to 0.21 ms on the branch — the
  result cache answers both.
- q13 and x05 on RocksDB, whose counters answered them already, 120 runs each,
  alternating by blocks of 30: 0.20 → 0.19 and 0.39 → 0.31 ms, CPU per query
  0.11 → 0.10 and 0.27 → 0.20 ms.
- Queries in rotation on one server (q11, x09, q13, x05 and two others, 20
  rounds): the same medians as in blocks; they do not push each other out.
- The other 33 kit queries, 48 warm runs each in four alternating blocks: sum
  of the CPU medians 102.7 → 102.9 ms on the snapshot, 161 → 155 ms on
  Stream, no single one outside the noise. All 38 answers equal to the kit's
  on the snapshot, Stream and RocksDB. Peak memory of a server that ran them
  all: 3,389 MiB on both on the snapshot, 191 → 195 MiB on Stream.

Synthetic data (2 million triples: a predicate with 500,000 objects once each,
one with 57,000 objects from 1 to 56,000 times, one with 1,000 objects of 1,000
different sizes, one with 31 objects, one with 50,000 objects twice each), CPU
time per warm query in ms, medians, base → branch:

| shape | memory (snapshot) | Stream | RocksDB |
|---|---|---|---|
| skewed sizes, the ten largest | 3.6 → 0.11 | 6.9 → 0.12 | 8.6 → 0.11 |
| skewed sizes, the ten smallest | 4.3 → 2.8 | 6.4 → 5.1 | 9.3 → 7.9 |
| skewed sizes, histogram | 5.0 → 0.40 | 8.8 → 0.66 | 68 → 0.60 |
| all once, any ten | 6.6 → 5.1 | 12.6 → 12.1 | 62 → 62 |
| all once, ten by the variable | 76 → 78 | 111 → 116 | 102 → 101 |
| all once, ten largest, then by the variable | 96 → 77 | 132 → 94 | 131 → 102 |
| all twice, ten largest | 4.7 → 3.8 | 7.3 → 5.5 | 7.6 → 6.2 |
| 1,000 sizes, ordered by an expression of the count | 2.8 → 0.80 | 3.5 → 1.3 | 1.4 → 1.2 |
| 31 objects, all of them | 0.97 → 0.07 | 0.70 → 0.13 | 0.14 → 0.12 |
| a sum that leaves the 64-bit integers (general path) | 12.5 → 13.0 | 15.7 → 16.7 | 76 → 81 |

- "Ten by the variable" on Stream in instructions (callgrind, one cold run,
  with making the summary): 616 → 619 million.
- A write between any two queries, the ten largest of the skewed predicate,
  warm median, base → branch: to another predicate 5.0 → 0.58 ms in memory,
  9.3 → 4.8 on Stream, 10.3 → 5.0 on RocksDB; to the same predicate 5.1 →
  3.4, 6.5 → 4.5 and 23 → 9.2.
- Ten by the variable itself over 12,000 objects of a few sizes, on Stream:
  with a write to the predicate before every query, so that the summary is
  made and never used, 0.8 to 1.5 ms CPU on base and 3 to 15 % more on the
  branch (five runs); without the writes 1.09 → 1.08 ms, in memory 1.03 →
  0.72 ms.
- The worst shape known: 20,000 named graphs of 6 triples each, every one
  below the size from which anything is kept. `GRAPH ?g { … GROUP BY ?o }`:
  50 → 55 ms CPU in memory (883 → 938 million instructions, 6 % more), 50 →
  56 on Stream; a sum over the graphs' counts: 60 → 64 ms (1,017 → 1,071
  million) and 61 → 64.

## Requests/Not yet

- `GROUP BY ?x LIMIT k` without an order, over a predicate with more groups
  than a summary names, still counts them on every run (equal to base). A
  summary could also name the 1,024 groups that come first in the solution
  order (12 KB): they are the answer when there is no key, no `HAVING` and no
  `DISTINCT`. Likewise the groups of the smallest size, for ascending order.
- The threshold of 2,048 triples and the bound of 8 MiB are constants, not
  options.
- The sizes of `?s ?p ?o GROUP BY ?p` are not kept: the predicates' counts are
  statistics already.
- `GROUP_CONCAT`, `SAMPLE`, and `SUM` and `AVG` with `DISTINCT` over the counts
  take the general path. A sum whose argument leaves the 64-bit integers is
  seen only after the groups were counted; the general path then asks for them
  again, which a store that does not keep them (over shards) counts twice.
