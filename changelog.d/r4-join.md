# r4-join — pair lists at hand are merged and scanned as slices

## Changelog

- **Counts over two predicates that share both variables merge the two pair
  lists.** `SELECT (COUNT(DISTINCT ?p) AS ?c) { ?m <director> ?p ; <actor> ?p }`
  and the other counts of such a star (`COUNT(*)`, `COUNT(?v)`, of the subject
  or of the object) walked the subjects of both predicates and looked each
  subject's objects up in both lists. Where a store has both lists in memory —
  the in-memory store, Materialize mode, named graphs, and the on-disk store in
  Stream mode when its list cache holds both — the lists are merged as a whole
  (new private module `query::pair_merge`): four parts of a block in turn,
  without a branch on what is compared, and by leaps where one list has nothing
  for long. Which of the two it is, is decided anew for each block. Counts over
  three and more predicates are walked as before, and so are those of a
  database small enough that the VS-tree is asked first (its rarest predicate
  has at most 65,536 subjects).
- **Two predicates whose objects have nothing in common are seen to at once.**
  Where the store has an index by object and a full walk of it does not pay, the
  walk is tried for a small, bounded part of what the other way costs, before
  any list is read. It is not tried where a few subjects show that none has both
  predicates.
- **Scans of one predicate read its pair list as a slice** where the list is in
  memory, in place of one call to the store for each candidate subject or for
  each pair. It also takes the place of the lists of candidate objects, if there
  are more than one for 128 pairs and a bitmap tells them (not where they are
  entities and literals, whose ids lie far apart). This is for scans that are
  read to their end: one that may stop early (`LIMIT`, `ASK`, `EXISTS`) reads as
  before.
- **Join steps of the in-memory store take their rows' objects from the pair
  list** when there are 8 rows or more and the predicate has at most 512 pairs
  for each of them. Before, only the stores out of core did so. The rules of the
  on-disk store, of RocksDB and of shards are the same as before.
- **The subjects of many FILTER values are found in one pass over the pair
  list**, in place of a count and a list for each value, where the list is in
  memory and the pass costs less, with a bitmap for the values here, too. A pass
  that comes past half of the predicate's triples, or past the limit that the
  counted way has, ends, and nothing is counted or read in its place.
- **Tests of ids against a candidate set use a bitmap** once enough of them were
  made (new private module `query::members`); a scan that is repeated for each
  row of the steps before it builds one, not one for each row. A bitmap takes
  8 MiB at most.
- No result and no order changes, with or without `ORDER BY`.
- API, additions only: the provided method `TripleSource::with_pairs_at_hand`
  (`false` by default); `EvalStats` fields `star_merges`, `star_merge_steps` and
  `value_set_passes`. A `TripleSource` that wraps another one should forward the
  method; without it queries run as before.
- Tests: the merge against sets, its leaps, its polls and its cuts
  (`query::pair_merge`); work counters for each rule and its limits
  (`star_count`, `candidate_scan`, `list_step`, `tests/dt_value_sets_work.rs`);
  random queries on every layout, in transactions and in named graphs
  (`tests/dt_index_aggregates.rs`, `tests/dt_step_lists.rs`,
  `tests/dt_value_sets.rs`).

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation), where the counts of a star are
  described: two lists at hand are merged; and, where scans are: a predicate
  scan reads the pair list as a slice if the store has it in memory.
- Where the docs tell implementors of `TripleSource` what to provide:
  `with_pairs_at_hand(pred, f) -> bool` lends the pair list if it is in memory
  already and says whether it did. It must not read anything, and asking must
  have no effect on what the store keeps or charges.

## Measured numbers

Base: the commit this branch starts from, same compiler. CPU time of the query's
thread, in ms. The machine was shared and ran at two speeds, so each number is
the best of 8 processes on each side, taken in turn; the median of the
processes is in brackets. IMDb kit, some 28 million triples; the answers were
the expected ones on all four layouts.

| query | snapshot | Materialize |
|---|---|---|
| q07 | 37.6 → 7.1, 5.3x (4.2x) | 37.0 → 7.8, 4.7x (4.2x) |
| q06 | 1.35 → 0.55, 2.4x (2.3x) | 1.11 → 0.89, 1.2x (1.5x) |
| q08 | 1.81 → 1.21, 1.5x (1.5x) | 2.85 → 2.35, 1.2x (1.4x) |
| q17 | 9.7 → 9.0, 1.1x (1.2x) | 12.8 → 11.6, 1.1x (1.1x) |
| q18 | 27.4 → 12.0, 2.3x (2.2x) | 30.2 → 17.5, 1.7x (2.0x) |
| q18 without its text filter | 71.9 → 47.1, 1.5x (1.5x) | 74.1 → 56.2, 1.3x (1.2x) |

- Stream: q08 takes 1.8 times fewer instructions. The other queries take as many
  as before, within 1 %: q04, q05, q06, q07, q09, q10, q12, q17, q18, x02, x07.
- RocksDB: no gain on the kit, as it keeps no list. First runs of 15 synthetic
  counts, joins, scans and `EXISTS` take as many instructions as before (0.95 to
  1.02 times); a count over two predicates of which one points to literals
  takes a quarter.
- Neighbours in memory (q04, q05, q09, q10): the best of 10 processes is within
  3 %, for q05 7 %, with the runs of both sides spread over a factor of two.

Synthetic data, 6 million triples, snapshot, ms:

- Counts over two predicates: all pairs shared 14.7 → 2.0; one points to literals
  13.5 → 1.8; objects apart 21.1 → 2.3. Runs of 1,000 or 100,000 subjects that
  only one has, sizes of 1:100, tiny predicates and hubs: equal or faster.
- The merge alone, 1 million pairs a side, against the walk by subject: 1:1
  20.4 → 5.1, all shared 11.1 → 4.8, runs of 100 pairs 0.64 → 0.67.
- Steps whose rows are in no order: 1.3x to 2.2x against the base, on the kit's
  data 1.4x to 1.6x (Materialize 1.2x to 1.6x). The list instead of the look-ups
  alone, all else equal: 1.35x to 1.6x. Fewer rows gain less: with 160 to 500
  pairs of the list for each, 1.2x to 1.6x on a snapshot (one shape 2.4x) and
  1.03x to 1.7x in Materialize mode, where the least are at the upper end.
- In an open transaction that changed one of the predicates: 1.1x to 7.5x in
  memory, equal on Stream. Thousands of named graphs of some 80 triples: a count
  in each 1.7x, a join 1.2x, other shapes and one graph alone equal.
- Worst cases found, in instructions, of 30 shapes on a snapshot and on Stream:
  an `EXISTS` for each outer row 1 % more, a join step of random subjects, one of
  few rows and a short scan with `LIMIT` 2 to 3 % more, a count that Stream walks
  3 % more; on RocksDB a join step of few rows 5 % more.
- Joins on a few thousand values that are entities and literals, and FILTERs that
  keep such values or more than half of the triples, over a list of 600,000 pairs
  in memory: as long as before (0.95 to 1.05 times).
- 1,000 random queries on snapshot, Stream and Materialize, 600 of them also in a
  transaction: the same rows in the same order as the base in all 4,800 runs.
  Another 7,700 in memory, on Stream and in Materialize mode, before, in and after
  a transaction, some with value sets and step lists forced: the same in 49,000.

## Requests/Not yet

- A star whose rarest predicate has at most 65,536 subjects is not merged where
  there is a VS-tree: the tree is asked first, as before. For most such stars the
  merge would be cheaper.
- q07 on Stream and RocksDB is as before. Its two lists do not fit the list cache
  of Stream together, and RocksDB has none. Both would gain from the merge as soon
  as a store holds the lists: nothing but `with_pairs_at_hand` would have to
  answer.
- Counts over three and more predicates are not folded into merges.
- The bitmap is not used to sort the lists of neighbours: it gained nothing.
