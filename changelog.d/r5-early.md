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
  triples at once and reads ahead, and two such walks are merged as two lists are.
  Where the two have hardly anything in common, or lie apart, it goes from triple
  to triple by searches as before. A walk whose list is kept leaves the page cache
  alone; one that may keep nothing, as a rule since the store changes all the time,
  leaves its pages there for the next one, up to half of the cache.
- Stream mode: the subjects of a predicate are taken from its pair list where that
  is in memory. (The package read that list for them, too, if there was none, as it
  would be of use later. That went when the packages came together, since the
  subjects alone are marked in a bit map now: the first runs of the kit take a
  fifth less without it. q18 and q17, which do look up the pairs, had more of it:
  the first run of q18 takes 124 ms in place of 93, and q17 settles after some
  thirty runs in place of the second. Both stay below the base.)
- **Star counts: a walk by object over predicates that are in memory is priced as
  the merge in memory that it is**, not as a walk on disk. Before, a query could
  take twenty times as long from the run on in which the shorter of two pair
  lists had been made.
- When it applies. Everything is worth something from the second query on over the
  same *predicates*; the text of the query does not matter. After a write the
  first query reads again. What a walk leaves is let in like any list, by use:
  where other queries fill the room for lists it has to wait until some of theirs
  were not asked for. While no other walk has come to it, it makes room for a list
  that a query has read, also for the first time, unless that is much shorter. A
  list that a write took away before anybody had used it makes the next ones wait
  a few queries, and so does a walk that found it needed little of what it read.
- **A star count that asks the VS-tree for its candidates merges two pair lists
  at hand, too**, where the candidates are many. That is so in stores of up to
  65,536 subjects. Before, it looked up each candidate in both lists, which took
  two to three times as long as the walk by object it was in place of.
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
- Accepted: with a write before *every* query, the second run of such a count
  fills the page cache, as the first one did before. That run alone takes as long
  as a first run used to; the first two together took up to 1.4 times as long as
  before where both predicates fit in the page cache, all 24 up to 1.1 times.
- Tests: random predicates and star counts between random writes, commits and
  rollbacks on all layouts against a database in memory; walks in blocks against
  the walk by triples for any block size and whatever part of the predicate is
  kept; walks that leave the blocks at any triple, over stretches that are dense
  and sparse in turn, leave a list without a gap; the accounts of what a walk
  leaves, who makes room for whom, and what counts as a use; work counters that
  hold the walk to searches where the objects are scattered, and to the page cache
  where it keeps nothing.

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

IMDb kit, Stream mode, base and this branch in turn on one machine;
milliseconds. All answers were compared with the expected ones.

| | base | this |
|---|---|---|
| all queries first + 5 warm runs, sum of the warm medians (three times) | 156, 160, 181 | 113, 121, 115 |
| the same, sum of the first runs | 851 to 901 | 807 to 850 |
| q07 warm (a count over two long predicates with a shared object) | 47 to 56 | 10.0 to 10.3 |
| q06 warm | 6.0 to 7.9 | 3.2 to 3.5 |
| q17 warm | 37 to 41 | 33 to 35 |
| all queries in turn, the first round (six times) | 836 to 882 | 696 to 781 |
| the same, a round of rounds 2 to 15 (three times) | 183, 182, 189 | 135, 140, 135 |
| the same, the last ten of 30 rounds | 121 to 122 | 115 to 118 |
| q07 in turn with all others: settled from round | 17 | 6 |
| q18, first run | 201 to 207 | 102 to 107 |
| q06, first run | 114 to 115 | 87 to 90 |
| x02, first run, all queries in turn | 9 | 11 to 13 |
| x02, first run after six runs of each query before it | 6 to 7 | 118 to 128 |
| a02, the same | 8 to 10 | 17 to 19 |

The settled time of q07 is the same as before (10 ms); it is there from the second
run on. x02 takes 250 to 290 ms on both where nothing came before it: it is fast
where an earlier query has left it the list it needs, and what is left at that point
has changed.
The other layouts did not change beyond the noise: rounds of all queries, memory 67
to 73 against 62 to 70, materialized 70 to 72 against 72, RocksDB 87 to 95 against
88 to 93.

Resident memory of the server after all queries, first + 5 warm runs: 149 MiB
before, 152 to 156 now, at most 149 and 172; after 16 rounds in turn at most 276
and 262, after 30 rounds 384 to 388 and 385 to 386.

Generated data, counts over two predicates that share subject and object, a fresh
server for each query, CPU time. The sum of the first *n* runs, this against the
base, where it is worst for any *n*:

| triples of the two | runs | worst for any n | all | at the end, base and this |
|---|---|---|---|---|
| 300 k, 300 k | 80 | 0.64 | 0.53 | 1.0, 1.6 ms |
| 20 k, 320 k | 80 | 0.97 | 0.20 | 1.0, 1.0 |
| 75 k, 300 k | 80 | 0.59 | 0.43 | 1.0, 0.7 |
| 300 k, 300 k, a hundred an object | 80 | 0.59 | 0.46 | 1.5, 1.0 |
| 1.2 M, 1.2 M | 100 | 0.60 | 0.42 | 5.2, 5.0 |
| 5 k, 1.5 M, neighbouring objects | 100 | 0.91 | 0.03 | 11.5, 0.2 |
| 5 k, 1.5 M, scattered | 300 | 1.00 | 0.94 | 1.0, 1.0 |
| 25 k, 1.5 M, scattered | 300 | 1.06 | 1.05 | 1.9, 1.9 |
| 75 k, 1.5 M, scattered | 300 | 1.09 | 1.09 | 1.0, 1.4 |
| 300 k, 1.5 M, scattered | 300 | 1.07 | 1.07 | 2.9, 4.7 |
| two of 200 k, dense and sparse stretches in turn | 60 | 1.03 | 1.03 | 0.9, 1.0 |
| the same against 1.2 M | 60 | 0.79 | 0.79 | 3.1, 3.5 |
| 30 k against 40 per cent of 1.2 M | 60 | 1.00 | 0.08 | 3.2, 1.1 |

With a write before every run, every second, fourth and eighth one, 24 runs, the
sums of these and of other shapes were 0.50 to 1.11, 0.39 to 1.17, 0.34 to 1.11 and
0.10 to 1.05 of the base's; queries of less than 0.3 ms are left out. Those above
1.05 take 0.4 to 3.6 ms a run.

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
- A walk that gives up drops what it has gathered. Where the triples a query asks
  for are dense at first and sparse later, the part at the start could be kept.
- A list goes with any write, also one that does not touch its predicate. With an
  epoch for each predicate most of these queries would not notice other writes.
