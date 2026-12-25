# r4-lists — long lists stay in memory on RocksDB, too, go by use, and are paid for by the look-ups they would spare

## Changelog

- **A RocksDB store keeps the long lists it reads.** Reading and sorting all
  pairs of a predicate of a few million triples takes several hundred
  milliseconds, and a RocksDB store did that for every query that needs them.
  It now keeps lists of 2,048 entries or more (a predicate's pairs, subjects or
  objects) and the sets of entities made of them, as the on-disk store does in
  Stream mode, until something is written: the next query finds them at hand,
  and the rules that need a list at hand (merging two of them, one pass for the
  values of a `FILTER`) apply on RocksDB as well. A list is kept under the
  number of the store's state that was read *before* the list; every write
  moves that number once it is applied, also one inside a transaction, a
  rollback, and a write that failed.
- **64 MiB for lists instead of 32**, and 16 MiB for the sets of entities as
  before, per open database, in Stream mode and on RocksDB.
- **What is kept goes by use, whatever a list was read for.** Before, a list
  that was read made room for itself, and queries that take turns, whose lists
  do not fit in together, read all of them each time. Now a list is let in
  while there is room, and after that only in the place of lists nobody has
  asked for since it was last asked for itself; else it is read, used and
  dropped. Lists in use stay, and one that is out of use makes room for another
  the second time that one is asked for.
- **Look-ups pay for the list that would have spared them.** A step of a plan, a
  star count, a scan for a few subjects or the values of a `FILTER` does without
  a list as long as look-ups, or a walk through the predicate in the order of
  its objects, cost less than reading all of it. That is right for one query
  and wrong for one that comes again and again. The store now adds up what is
  spent that way, and takes it off the price of the list, if that has a place.
  - *On RocksDB* look-ups pay for all of it: then the next query that would
    spend at least a thirty-second of the price reads the list, once. The query
    that does so takes longer that one time: about as long as all those before
    it together, whose time it spares the ones after it.
  - *In Stream mode* they pay for three fifths of it, so only a query whose own
    look-ups cost two fifths of the price or more reads the list, the second or
    third time it comes. That is where the on-disk store drew the line before,
    too, so the Stream mode gains little here. Paying in full was built and
    measured there, and is not taken: a look-up takes about a microsecond, so
    that a list of millions of pairs was paid for only by the fourth to sixth
    run of a query, and that run took up to 6 times as long as the ones before.
  - A write empties the sums together with the lists. A list that was gone (by a
    write, or for another) before it had spared its readers twice its price
    costs three times as much the next time, then nine times, so that a store
    that is written to all the time soon buys none in vain.
- Answers, and the order of rows without `ORDER BY`, are the same.
- API: `TripleSource::note_lookups(pred, cost)`, new, with a default that does
  nothing: what a reader has spent on doing without the pair list of a
  predicate. A `TripleSource` that wraps another one should forward it.
  `EvalStats::list_rent`, new: the sum of what the queries of an evaluator have
  reported. `with_so_by_p_for_lookups` stays, but no store of this crate treats
  it unlike `with_so_by_p` any more, and `pair_list_cost` no longer gets lower
  by being asked twice, but by the look-ups that follow.
- A page that is not in the page cache is read straight into the buffer the
  cache shares, not into one on the stack that is copied.
- The cache moved from `src/kvstore/list_cache.rs` to `src/store/list_cache.rs`,
  next to the accounts of early scans (`list_account.rs`).
- Tests: `tests/kept_lists.rs`, for Stream and, with the feature, RocksDB:
  databases that keep lists, in much room and in little, against one that keeps
  none, between random writes, commits and rollbacks, rows and their order; and,
  in numbers of lists read, queries that come again and again, that take turns
  in room for four, three, two lists and one, and that are asked between writes.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, "Stream 模式常驻内存的东西": the cache of long
  lists is 64 MiB now (it says 32), plus 16 MiB for sets of entities, **per open
  database**. The same holds for a RocksDB store, whose memory was the block
  cache (256 MiB, shared) and what RocksDB itself needs. A server with several
  databases open has up to 80 MiB for each. There is no configuration key. A
  write to a database empties its lists.
- `docs/DEPLOY.md`, where it says what memory a server needs: the same.
- `docs/DESIGN.md` §10, where it lists the ways a step or a count can take:
  which list is read is decided by its price against that of the look-ups, and
  what earlier queries have spent on look-ups counts
  (`src/store/list_account.rs`, `src/store/list_cache.rs`).
- `docs/REFACTOR_BACKLOG.md` (analytics#6) mentions "`DiskTriples`' 32 MB list
  cache (oldest first out)": 64 MiB, and by use, now.
- Anyone who measures: on a server just started, or after a write, the first
  runs of a query are not yet the ones it settles at; a single slow run
  in between is a list being read for all that follow. `EvalStats::list_rent`
  and `kept_list_counts()` of the stores say what happened.

## Measured numbers

IMDb kit, some 28 million triples, all 38 queries in turn in one process, 12
rounds (scratch harness), query result cache off as always in the kit (the
product has it on, and then answers a text it has seen, with nothing written
since, from there). CPU time of the query's thread in ms. Base: the commit this
branch starts from, same compiler. The machine was shared and ran at two speeds:
runs of the two sides in turn, and the least of the series' medians. The answers
were the expected ones on all four layouts (`devcheck.py --all`).

RocksDB, rounds 4 to 12, two pairs of series:

| query | base | branch | |
|---|---|---|---|
| q07 | 195 | 8.0 | 24x |
| q18 | 104 | 9.6 | 11x |
| q14 | 77 | 20 | 3.9x |
| q08 | 55 | 3.6 | 15x |
| q17 | 47 | 24 | 2.0x |
| q06 | 13.8 | 2.1 | 6.5x |
| all 38 | 512 | 82 | 6.2x |

- What that costs first: the lists are read in rounds 1 to 3 (seven of them),
  and round 2 takes 1.6 times as long as in the base; three rounds together
  1.0 times. By itself, q07 takes as long as before the first time (350 ms),
  2.3 times the 290 ms of the base the second time, and 12 ms from then on. q18 has
  its lists after the second and third run, q08 after the second, q17 after the
  fifth, eighth and ninth; such a run takes up to 3 times as long as one of the
  base.
- From round 4 on no list is read, and no query of 1 ms or more takes more than
  1.1 times its time in the base, in any round of the series during which the
  machine kept its speed. The same holds with room for two thirds of what the kit
  wants (35 MiB in place of 64): q07 is as slow as in the base then, as its two
  lists find no place, the others are as fast as in the table, and the sum is
  half of the base's.
- A write before each query: as in the base (all queries 599 → 601 ms a round,
  the slowest single ones within 5 %).

Stream, rounds 4 to 12, six series on each side: no gain in the kit (sum 197 →
187 ms, single queries 0.87 to 1.04 times, with 64 MiB and with 27 MiB, which is
two thirds of what its lists take). No list is read from round 4 on; in the base
one still was now and then. Instructions of a warm run: q04, q05, q07, q08, q10,
q14, q17 and q18 take 0.92 to 1.0 times those of the base. Look-ups that pay in
full take about a third off the sum, once the lists are there (q07 from 47 to
11 ms), but for the two late runs described above.

Synthetic data (2 million triples), a write after every 1, 2, 3, 4, 6, 12 and 24
queries, 48 of them, mean CPU time: a query that pays for one list, on RocksDB,
as in the base up to 4 (0.7 to 1.26 times, spread of the machine included), then
0.92, 0.79 and 0.54 times; a count that pays for two, 0.96 to 1.01 times up to 4,
then 0.44, 0.22 and 0.12 times. Stream: no list is bought, equal within the
spread.

Memory (server after the whole kit, `VmRSS`): RocksDB 1,214 → 1,253 MiB, Stream
141 → 135 MiB, the other layouts as before. The lists held are 51 MiB on either
store. The most that can be new is 80 MiB for each open RocksDB database and
32 MiB for each in Stream mode. An on-disk and a RocksDB database open in one
process keep their lists apart, 51 MiB each, and neither reads one after the
third round.

A page that the system has in memory, read into the page cache: 5,500 → 4,700
instructions, 1.1 → 0.75 microseconds.

## Requests/Not yet

- Stream does not reach what was hoped for of q07, q17 and q18: they are as fast
  as before. Two ways are open. A list could be read in the background once it is
  paid for, so that no query has to wait for it: then look-ups can pay in full
  there, too (`PAIR_LEFT_COST` in `src/kvstore/store.rs` set to 0 does that). Or
  reading and sorting a list could be made cheaper.
- A write empties the whole cache, also of lists of predicates it does not touch
  (`docs/REFACTOR_BACKLOG.md` has that already for the on-disk store; it holds
  for RocksDB now, too).
- There is no key for the budget; `debug_set_list_budget` of the two stores is
  for tests.
