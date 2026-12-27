# r5-early — Stream mode: a walk by object leaves the list it has read

## Changelog

- **Stream mode: counts over two long predicates that share their object settle
  after a few runs, not after twenty.** `SELECT (COUNT(DISTINCT ?o) AS ?n) { ?s
  <p> ?o . ?s <q> ?o }` goes through both predicates in the order of their
  objects. That order is the order of the index, so what such a walk has read is
  a list already: it is now kept as one, and the next query over the predicate
  goes through it in memory. Nothing is read that the query does not need, so no
  run takes longer because of the list. Before, such queries walked the index
  each time until the pair lists had been made in pieces.
- **The walk itself is faster.** After its first few leaves it hands out many
  triples at once, reads them past the page cache where the predicate is longer
  than that has room for, and two such walks are merged as two lists are. Where
  the two have hardly anything in common, or lie apart, it goes from triple to
  triple by searches as before.
- **Stream mode: the subjects of a predicate are read together with their
  objects** where the predicate has about one triple a subject and its pair list
  takes at most an eighth of the room for lists and nobody's place. That costs no
  more than reading the subjects alone did, and the pair list is there for the
  look-ups that usually follow.
- **Star counts: a walk by object over predicates that are in memory is priced as
  the merge in memory that it is**, not as a walk on disk. Before, a query could
  take twenty times as long from the run on in which the shorter of two pair
  lists had been made.
- When it applies. Everything is worth something from the second query on over the
  same *predicates*; the text of the query does not matter. After a write the
  first query reads again. What a walk leaves is let in like any list, by use:
  where other queries fill the room for lists it has to wait until some of theirs
  were not asked for. A list that a write took away before anybody had used it
  makes the next ones wait a few queries.
- Where a merge of the two pair lists would be shorter than the one of what the
  walks left, since the subjects in common are neighbours, the lists are still
  made, in pieces and by those who gain from them, as before.
- Answers and the order of rows are the same as before. No setting, no format
  change.
- Memory: within the 64 MiB of the lists. What a walk is about to keep counts as
  taken from its first block on, so several walks at once stay within them, too.
  8 bytes a triple.
- API, additions only: provided methods `ByObject::in_blocks` and
  `ByObject::at_hand` (both `None` unless a store overrides them) with the trait
  `BlocksByObject` and the type `PartByObject`. `KeptListCounts` (hidden, for
  tests) has a new field `gathered`.
- Tests: random predicates and star counts between random writes, commits and
  rollbacks on all layouts against a database in memory; walks in blocks against
  the walk by triples for any block size and whatever part of the predicate is
  kept; the accounts of what a walk leaves; work counters that hold the walk to
  searches where the objects are scattered.

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, "Memory a database keeps for its queries", the row of the
  lists: "Lists of 2,048 entries or more: a predicate's pairs, by subject or by
  object, its subjects, its objects | Stream mode and RocksDB, per database |
  64 MiB | none | any write". The pairs by object are kept in Stream mode only.
  The total does not change.
- `docs/STORAGE_BACKEND.md`, where `TripleSource::by_object` is described: a
  store may hand out blocks (`in_blocks`) and keep what was read for them; `end`
  says what the walk would have cost with nothing kept, which is what the rent of
  the pair lists is paid from. `at_hand` says what lies in memory. A store that
  has neither needs no change.
- `docs/DESIGN.md`, the walk by object of a star count: two walks are merged in
  blocks. The rules when they are not are in the module docs of
  `src/query/star_count.rs` and `src/kvstore/pos_order.rs`, those of what is kept
  in `src/store/list_cache.rs`.
- `docs/REFACTOR_BACKLOG.md`: under "Not yet" below.

## Measured numbers

IMDb kit, Stream mode, base and this branch in turn on one machine that other
builds were running on; milliseconds.

| | base | this |
|---|---|---|
| all queries first + 5 warm runs, sum of the warm medians (three times) | 161, 166, 174 | 108, 132, 116 |
| the same, sum of the first runs | 863 to 938 | 851 to 963 |
| q07 warm (a count over two long predicates with a shared object) | 51 to 55 | 9.7 to 10.2 |
| q06 warm | 5.7 to 7.0 | 2.7 to 2.9 |
| q17 warm | 38 to 42 | 32 to 41 |
| all queries in turn, a round of rounds 2 to 15 (three times) | 219, 209, 198 | 172, 155, 150 |
| the same, the last ten of 30 rounds | 132 to 138 | 123 to 132 |
| q07 in turn with all others: settled from round | 17 | 6 |
| q18, first run | 197 to 223 | 110 to 132 |
| x02, first run in the kit (alone it takes as long on both) | 6 to 9 | 120 to 180 |

The settled time of q07 is the same as before (8 to 10 ms); it is there from the
second run on. The other layouts: rounds of all queries, memory 73 to 76 against
56 to 63, materialized 64 to 66 against 64 to 66, RocksDB 83 to 86 against 82 to
86.

Resident memory of the server after all queries, first + 5 warm runs: 148 MiB
before, 155 now, at most 148 and 172; after 30 rounds in turn 300 and 321.

Generated data, counts over two predicates that share subject and object, a fresh
server for each query, CPU time. The sum of the first *n* runs, this against the
base, where it is worst for any *n*:

| triples of the two | runs | worst for any n | all | at the end, base and this |
|---|---|---|---|---|
| 300 k, 300 k | 200 | 0.73 | 0.70 | 0.9, 1.2 ms |
| 20 k, 320 k | 150 | 1.00 | 0.28 | 0.8, 0.9 |
| 75 k, 300 k | 200 | 0.68 | 0.60 | 0.8, 0.6 |
| 1.2 M, 1.2 M | 150 | 0.70 | 0.48 | 4.5, 4.4 |
| 5 k, 1.5 M, neighbouring objects | 60 | 0.99 | 0.05 | 12, 0.1 |
| 5 k, 1.5 M, scattered | 250 | 1.03 | 0.92 | 0.9, 1.0 |
| 25 k, 1.5 M, scattered | 250 | 1.18 | 1.12 | 1.4, 1.4 |
| 75 k, 1.5 M, scattered | 250 | 1.09 | 1.08 | 0.9, 0.9 |
| 300 k, 1.5 M, scattered | 420 | 0.91 | 0.91 | 2.6, 2.7 |

With a write before every run, every second, fourth and eighth one, 24 runs, the
sums were 0.6 to 1.09, 0.47 to 1.04, 0.31 to 0.99 and 0.09 to 1.02 of the base's.
The 1.09 (1.02 to 1.09 in four tries, 3.6 ms a run) is a count of objects with a
hundred triples each and a write before every single query.

## Requests/Not yet

- Where a VS-tree is there (the server's default) a star of a predicate of up to
  65 thousand subjects asks it for the entities that have both predicates before
  it counts: 0.7 to 1.2 ms, where the merge in memory that follows takes 0.2 to
  0.3. The same holds for two pair lists at hand, as before. It could do without
  the tree where a merge in memory is that short.
- The kept triples by object take 8 bytes each. With each object once, and where
  its subjects begin, they would take a fifth less and the merge of two long
  predicates a quarter less time (6.3 against 8.1 ms measured in a trial).
- RocksDB walks by object from triple to triple, as before: it hands out no
  blocks and keeps nothing of the walk, so it gains nothing here.
- The first run of a query that comes later in a mix may take longer than before,
  when a list that an earlier query used to leave for it is not in its place any
  more; the first runs of all of them together take less.
