# r3-agg1 — aggregates of one triple pattern from the indexes, ORDER BY keys only where they matter

## Changelog

- **Counts over one triple pattern come from the store's statistics.** A
  query whose only results are `COUNT(*)`, `COUNT(?v)` and
  `COUNT(DISTINCT ?v)` over `?s ?p ?o`, `?s <p> ?o` or one with a constant
  end reads no triple any more; before, only `COUNT(*)` alone did. All
  counts of the query are answered that way or none. Streamed as before: a
  pattern that repeats a variable, a predicate with 2^31 triples or more,
  and a distinct count for which the store has to look at more than 4,096
  keys: those a transaction changed, or, over shards, the lists they gather.
- **`OPTIONAL`s that cannot change a count are not evaluated**: at the end
  of the WHERE clause of such a query, `OPTIONAL { ?c <p> ?o }` with `?c`
  always bound, `?o` used nowhere else and at most one triple of `<p>` per
  subject by the statistics; its mirror form; and one whose ends are both
  given.
- **`GROUP BY` one variable of one triple pattern reads the groups from an
  index**: `SELECT ?o (COUNT(*) AS ?n) { ?s <p> ?o } GROUP BY ?o`, the same
  by `?s`, and `?s ?p ?o` by `?p` in a store with at least four triples per
  predicate of its dictionary (a small named graph shares a large one, and
  is scanned as before). Every aggregate must be a count of the
  group's rows, and `HAVING`, the projections and the `ORDER BY` keys pure
  expressions over the counts (the last two also over the grouping
  variable); any other query is evaluated as before. The rows and their
  order, with or without `ORDER BY`, are the same.
- **`ORDER BY` keys of a sub-`SELECT` that the query around it cannot see
  are not computed**, for example the tie-breaking `?s` below a sum over the
  largest counts.
- **Sorts compute a later key only for the rows that tie on the earlier
  ones**, rank the keys of a column that repeats few of them before they
  order its rows, and read the terms in id order when a big sort runs over
  an out-of-core dictionary; group rows under a `LIMIT` without `DISTINCT`
  are ordered as far as `OFFSET + LIMIT` only. A sort now polls the cancel
  flag; before, a query could not be cancelled while it sorted. A sort of
  2^32 rows or more is refused with an error.
- **Fix: ties between `NaN` keys.** `ORDER BY ?v` without `LIMIT` over
  `"NaN"^^xsd:double` and `"NaN"^^xsd:float` grouped the rows by datatype.
  They tie, so they keep the solution order, as they did with a `LIMIT`.
  This is the only change of an order.
- The statistics of `TripleSource` (`triple_count`, `distinct_subjects`,
  `distinct_objects`, `num_predicates`, `pred_card`, `pred_distinct_subj`,
  `pred_distinct_obj`) are **exact by contract** now; every store of the
  crate is, checked by a test. An implementation outside the crate that
  estimates them would now give wrong counts, not only worse plans.
- A damaged page that such a count, group or key used to read, and no longer
  reads, no longer fails that query (as for `COUNT(*)` of one pattern
  before).
- When no `ORDER BY` key of a sub-`SELECT` is left and a `LIMIT` stays, the
  sub-`SELECT` stops early: same number of rows, but an error that only the
  unread rest would have raised (a property path's duplicate budget) no
  longer occurs.
- The store over shards (`ShardedStore`) and the checked view of a cluster
  answer `TripleSource::count_so_by_p` as `pred_card`, from the shards'
  counts; before, they gathered the predicate's pair list for its length.
- API, additions only: provided methods `TripleSource::object_counts`,
  `with_so_by_p` and `distinct_stat_probes` with the types `ObjectCounts`,
  `ObjectRun`, `DistinctStat` and `PairListVisitor`; provided method
  `DiskTermSource::visit_sorted`; `EvalStats` fields `index_counts`,
  `index_groups`, `skipped_optionals` and `unseen_keys`.
  `EvalStats::heap_topk` does not count queries whose groups come from an
  index: they are ordered without a heap. The rules are off with
  `TopKOptions::early_termination` off, the cuts at `OFFSET + LIMIT` with
  `bounded_heap` off.
- New modules `query::index_agg` and `query::key_order` (private), new test
  file `tests/dt_index_aggregates.rs`: the statistics and the new reads
  against the triples, and random aggregate queries with and without the
  rules, on every store, in and after transactions.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation): counts and groups of one pattern
  from the indexes, `key_order` as the one place that sorts by `ORDER BY`
  keys, the unseen keys of a sub-`SELECT`.
- `docs/REFACTOR_BACKLOG.md` part K, items on case B and on term-cache
  survivors: `id_to_value_bulk` is no longer what a big sort decodes the
  dictionary's terms with; `key_order` reads them through
  `Dictionary::visit_sorted`, which admits nothing to the term cache either.
  The query's id memo is not read by a big sort any more, only left alone.
- Where the docs tell implementors of `TripleSource` about the contract: the
  statistics are exact ("Statistics are exact" and "Whole-predicate reads"
  in the trait's docs).

## Measured numbers

IMDb kit, `gserver` release builds of base and branch by the same compiler
(1.89, `rocksdb`), query cache off, five warm runs after the first, both in
one session. Other jobs kept the 4-vCPU machine loaded (load average 7 to
9), so differences below 1.5x between single medians mean nothing. First
run / warm median in ms, base → branch; every answer equal to the kit's.

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| x10 | 678 / 602 → 1.6 / 0.17 | 2703 / 1911 → 9.5 / 0.13 | 752 / 640 → 2.0 / 0.17 | 3391 / 3372 → 0.8 / 0.27 |
| x03 | 193 / 172 → 3.3 / 0.11 | 230 / 205 → 0.4 / 0.16 | 205 / 175 → 0.3 / 0.10 | 311 / 291 → 1.7 / 0.31 |
| q11 | 560 / 470 → 63 / 62 | 766 / 590 → 228 / 84 | 536 / 612 → 65 / 56 | 952 / 909 → 345 / 190 |
| q13 | 92 / 86 → 14 / 4.7 | 159 / 106 → 14 / 13 | 107 / 112 → 12 / 4.1 | 346 / 217 → 1.0 / 0.63 |
| x05 | 57 / 56 → 4.7 / 3.3 | 128 / 73 → 8.4 / 2.1 | 74 / 68 → 4.3 / 2.8 | 147 / 140 → 1.6 / 0.81 |
| x09 | 1690 / 2201 → 182 / 160 | 2265 / 2420 → 192 / 170 | 1953 / 2077 → 138 / 148 | 2315 / 1947 → 678 / 341 |

- Neighbours measured with them (q12, q07, x02, x07, q14, q18) and all 38
  kit queries on the snapshot and on Stream: no change outside the noise.
  The queries whose single medians differed by more than 1.3x (q02, q03,
  q04, q05, q15, q16, q19, a01, x02, x07, x08) were run again, base and
  branch alternating, 25 to 200 warm runs each: equal minima, and equal
  medians or no consistent difference.
- Peak memory of a server that ran the whole kit on Stream: 670 → 222 MiB;
  on the snapshot 3.85 → 3.41 GiB (2.47 GiB after opening).
- The sort by levels, instructions (callgrind, Stream), against the branch
  without it: a query over about 0.7 million group rows ordered by their count,
  then two variables, cut by a LIMIT of 200,000: 9.0 → 6.8 billion, of which
  the sort 4.1 → 1.9 (warm median 1436 → 1033 ms); a sort of about 0.4 million
  rows whose second key every row needs: 3.09 → 3.11 billion (equal times).
  No kit query sorts enough rows to show it once the groups come from an
  index.
- Synthetic data, instructions of the sort alone (callgrind, 20,000 rows),
  base → branch: by an IRI with 2,000 different values in two namespaces
  28.2 → 17.1 million; by a number with 100 different values 23.6 → 10.4; by
  both 33.9 → 21.2; by a title, all different, 97.8 → 78.7.
- Synthetic data, 2,000 named graphs of a few triples under a dictionary of
  20,000 predicates, `GRAPH ?g { SELECT ?p (COUNT(*) AS ?n) … GROUP BY ?p }`:
  about 10 ms on both (asking every predicate for its count, as the rule did
  at first, took 140 to 230 ms). Looking at a sub-`SELECT` that no rule
  takes costs a few thousand instructions, about a microsecond, per
  evaluation: 12% more for these graphs of a few triples.
- Small heap blocks held at once by the grouped, sorted case of
  `tests/alloc_blocks_per_solution.rs` (15,057 synthetic groups): about
  15,300 by the test's table → 204 (memory) and 265 (Stream).

## Requests/Not yet

- The count of a star of patterns from the per-subject runs is the next
  package's; it can use `TripleSource::with_so_by_p`.
- `GROUP BY` with an aggregate other than a count, or over more than one
  pattern, still materializes the solutions.
- On stores that answer `None` to `object_counts` (in memory, sharded,
  cluster), groups by object take one pass over the predicate's pair list
  with a counter per id. An in-memory index by predicate and object could
  give them directly; not worth its memory for one query shape.
- `key_order` could take over the keys of the bounded heap too
  (`KeyMemo` in `aggregate`); left alone, since no query measured needed it.
