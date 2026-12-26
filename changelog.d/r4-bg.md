# r4-bg — in Stream mode the readers make their long lists in pieces, so no run has to buy one

## Changelog

- **Look-ups pay in full in Stream mode, too, and no query waits for it.** The
  on-disk store adds up what queries spend on doing without the pair list of a
  predicate (look-ups, walks by object). Up to now that could pay for three
  fifths of the list at most, because the query that came last had to read and
  sort all of it: paid for in full, that run took up to six times as long as the
  ones before. Now, once the whole price has been spent, the list is begun, and
  each query that does without it does a *piece* of the work when it is through
  with its own: at most about half as much again as it has just spent, never
  more than a million steps. When the last piece is done the list is at hand for everyone.
  - One list per store is in the making at a time, only one that has a place in
    the cache, and never in the place of lists that are in use. No thread is
    started; an idle store does nothing.
  - A query that needs the list itself while it is half done finishes it, and
    pays for what is left.
  - A query that was cancelled does no piece. A piece itself is not
    interrupted: it is bounded by the million steps above, some milliseconds.
  - A write, a rollback or closing the store drops an unfinished list. Lists that
    were begun in vain are begun later the next time (three, then nine times the
    price).
  - An unreadable page or a wrong pair count in a piece ends the making, is
    counted and logged once, and does not touch the answer of the query that did
    the piece. A query that *needs* the list reports the error as before.
- **Reading a long list from disk takes a third to a half less time**, in one go
  or in pieces: keys are taken from the leaves in passing, pages are read up to
  16 at a time and do not displace what the page cache holds, and the pairs are
  put in order by counting rather than by comparing. This is what a store gains
  that is written to too often for lists to last. Lists under 2,048 pairs are
  read as before (at 512 pairs the new way was slower: 16 against 12 ns a pair).
- RocksDB stores keep to buying a list at once; Memory and Materialize mode have
  no such lists. Nothing changes there.
- Answers, and the order of rows without `ORDER BY`, are the same.
- API: `KeptListCounts` has the new fields `making`, `making_bytes`, `pieces`,
  `steps`, `made`, `given_up` and `failed`.
- Tests: `tests/kept_lists.rs` (queries that do without a list make it; few are
  made in vain between writes); in the crate, every list lent over 1,500 random
  steps of reads, writes, rollbacks, compactions and reopens against a fresh
  read, eight readers that share the pieces of one list, damaged and truncated
  files, a store closed with a list half done, cancelled readers.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, "Stream 模式常驻内存的东西": besides the 64 MiB of
  long lists and 16 MiB of entity sets, **one list in the making**, up to 64 MiB
  at 16 bytes a pair, for as long as it takes and per open database. It takes
  up to twice the room of the finished list.
- `docs/DEPLOY.md`, where it says what memory a server needs: the same. A server
  in Stream mode that fills its lists needs some 40 to 60 MiB more than before.
- `docs/DESIGN.md` §10: the price of a list, `src/store/list_cache.rs` ("Lists
  made in pieces") and `src/store/list_making.rs`.
- The statement for the previous change, that in Stream mode look-ups pay for
  three fifths of a list and the kit gains nothing there, no longer holds.
- Anyone who measures: in Stream mode a query settles only after its lists have
  been made, which took 15 rounds of the kit. Before that its runs are up to
  1.5 times as long. `kept_list_counts()` says whether any are still coming.

## Measured numbers

IMDb kit, some 28 million triples, all 38 queries in turn in one process, CPU
time of the query's thread, query *result* cache off as always in the kit (the
product has it on). Base: the commit this branch starts from, same compiler
(1.89). Answers and their order were the same in every run, and the expected ones
on all four layouts (`devcheck.py --all`).

The machine was shared, and the same program could be twice as slow a minute
later. Two processes one after the other therefore say little about a query of a
few milliseconds. The figures of the next table come from the two sides **in
lockstep**, a round of one, a round of the other, each on its own copy of the
database. Four series of 60 rounds, all reported; rounds 21 to 60.

| | base ms | branch ms | |
|---|---|---|---|
| q07 | 50.5 | 11.7 | 0.18 to 0.25 |
| q06 | 9.4 | 3.4 | 0.35 to 0.37 |
| q17 | 37.6 | 22.3 | 0.56 to 0.61 |
| q10 | 2.9 | 2.3 | 0.78 to 0.83 |
| q08 | 5.6 | 5.0 | 0.85 to 0.91 |
| q18 | 38.0 | 37.8 | 0.99 to 1.01 |
| all 38 | 145 to 167 | 87 to 105 | 0.63, 0.60, 0.63, 0.59 |

No query of 1 ms or more settles above 1.06 times its time in the base. The sum
is above 100 ms in two of the four series, so "below 100 ms" is not claimed.
Ten earlier pairs, one process after the other and some of them with an earlier
state of the branch, gave 0.59 to 0.71.

**What it costs first.** The gain is one of long sessions.

- Lists are begun in round 4 and arrive in rounds 5, 10, 11 and 15; some 22
  million steps in 167 pieces, none in vain. Rounds 4 to 10 take up to 1.17
  times as long as in the base. All rounds together are 1.04 times the base's
  after 10 rounds, even after 12, 0.83 times after 26 and 0.72 times after 60.
- A server that is asked each query six times in a row and then the next one
  (`devcheck.py`, one run a side) gains nothing: 1.07 times the base's sum of
  warm medians.
- CPU time of the whole process, all rounds and start-up: 0.71 to 0.74 times in
  60 rounds, 0.81 to 0.93 times in 26.

**No slow run while lists are made.** From the third run on, none of the runs up
to the 16th took more than 1.5 times the median of the runs before it. The
highest was 1.45 times (q04) in lockstep and 1.49 times (x01) in the earlier
pairs. x01, whose 2.1 ms are followed by a piece of up to 1 ms, stays near 1.4
times for several rounds. Asked alone, 40 times: q06 at most 1.34, q07
1.35, q17 1.20 times. On one core: 1.49 times (x01).

After the 16th run 6 of the runs of q07 were above 1.5 times (up to 2 times, 8 →
16 ms); in the base there was one such run in all, of q04. No list was worked on
in those rounds: the counters stand still from round 15 on. q07 goes back and
forth between 7 to 8 and 12 to 13 ms, as it does in the base between 41 to 43 and
50 to 52. The likely reason is the machine, which a run that now does little but
read memory feels more; that was not proved.

**Where it is slower.** Of seven short queries taken by themselves (q02, q04, q05,
q09, q14, q16, x01; two series of 450 rounds in lockstep) q04 settles at 1.24 and
1.29 times its time in the base (1.6 → 2.1 ms). q05 (0.77) and x01 (0.6) gain
more, and the sum is 0.94 and 0.96 times. A third to a half of that is q04 using
the list where look-ups would be faster in this company; by itself, and among all
38, the list is the faster way for it. The rest was not explained: it is neither
page faults nor what x01 leaves in the CPU's caches.

Other settings, one process after the other, all pairs:

- Four clients, 13 rounds each, CPU time of the process: 0.74, 0.70, 0.77 times;
  the same number of steps as with one, so nothing was read twice.
- One core: 0.69 and 0.61 times; a third pair met a disturbance (0.27) and does
  not count.
- Files dropped from the system's page cache before each query, wall time, two
  pairs: 0.74 and 0.66 times. Runs above 1.5 times occur on both sides (up to 3.9
  times in the base, 2.0 in the branch).
- Room for 35 MiB of lists: 0.84 and 0.77 times. For 24 MiB: 0.96 and 0.87 times,
  at the same CPU time of the process.
- A write every 1, 3, 8, 24 and 60 queries, three pairs each, CPU time of the
  process: 0.78 to 0.98 times. All of that is the faster reading: no list was
  begun. Every 152, 228 and 342 queries, two pairs each: 0.90 to 0.93 times but
  for one of 1.10, with one list given up in each; every 570: 1.02 and 0.94 times.
- Writes, median / 99th percentile / longest, with one every query: single 1.0 /
  5.6 / 8.9 → 1.1 / 6.2 / 10.9 ms, batches 3.8 / 5.0 / 6.8 → 4.0 / 5.3 / 6.1 ms,
  commits 3.1 / 4.5 / 5.2 → 3.4 / 5.1 / 7.7 ms. They wait for the disk, and single
  runs of a side differ by more than the sides do. While a list was in the making
  there were too few writes for a tail (15 single ones a run).
- Materialize, three series in lockstep: 0.98, 0.98, 1.02 times. Memory and
  RocksDB, one `devcheck.py` run a side: 0.96 and 0.95 times. No pieces there.

Memory: in the rotation 99 → 135 MB at the end and 105 → 153 MB at the peak. The
server after `devcheck.py --all`: 134 → 194 MiB, which is more than the rotation
shows; RocksDB 1,253 → 1,255 MiB, Materialize and Memory as before.

Reading a list by itself (synthetic data, ns a pair): 2,048 pairs 12.7 → 8.9,
8,192 pairs 13 → 8.3, 65,536 pairs 18 to 23 → 9 to 10, 400,000 pairs 24 to 30 → 17.

## Requests/Not yet

- q18 is not helped (0.99 to 1.01 times). What it spends its time on was not
  looked into here.
- When a list is at hand, an on-disk store takes it for any step of eight rows or
  more (`in_reach` in `src/query/list_step.rs`). q04 above suggests that a few
  look-ups can be cheaper than searching a list of millions of pairs. Where the
  line is depends on what else is asked, so no rule was put in.
- RocksDB still buys its lists in one run, in the first three rounds of the kit,
  and such a run takes up to three times as long. Making them in pieces there was
  not tried. What puts the pairs in order (`src/store/list_making.rs`) knows
  nothing of the file they come from; the part that reads them in pieces is the
  on-disk store's own.
- A write still empties the lists of all predicates, and the one in the making.
