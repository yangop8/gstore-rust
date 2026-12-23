# r3-scan — scans that may stop early walk first, listed seeds are kept

## Changelog

- **`ASK`, `EXISTS` and `LIMIT` over `?s <p> ?o` or `?s ?p ?o` no longer
  read a whole predicate for a few solutions** on the on-disk database in
  Stream mode and on RocksDB. Neither store has an index of a predicate in
  subject order, so a scan of one reads all its pairs and sorts them first.
  Where the streaming executor knows that its reader may stop, the store now
  goes from subject to subject instead, for as long as that costs less than
  the list, and then goes on in the list behind the last pair it gave. The
  triples and their order are the same. RocksDB did this for 64 subjects at
  most, whatever the reader wanted.
- **What such walks may cost is bounded over a series of queries, too**
  (`store::list_account`, private): the store keeps an account per predicate.
  - A list the list cache would keep (Stream, up to 32 MiB): the walks of
    all queries, and of all evaluations of an `EXISTS`, are added up, and when
    they have cost what the list does, it is read and kept: at most twice
    the price of the list, once. The lower price that a count over a star
    pays for a list asked for the second time counts here as well. A change
    of the store, which empties the cache, starts the sum again.
  - A list that is not kept (RocksDB; Stream above 32 MiB): only a walk that
    ended in the list after all is a loss. The losses are added up, less what
    walks that were stopped in time saved; above half a list no walk is made
    beyond the 64 subjects of before, and each list read wears off an eighth.
    A change of the store does not make up for a loss.
  - On RocksDB a walk also pays for the blocks it has to read, as the block
    cache does not hold them (by RocksDB's own counter of the thread): the
    subjects of a predicate that few have lie far apart, and each may cost a
    block of its own.
- A walk looks at the cancel flag at least every 1,024 subjects, also where it
  finds nothing to hand out. On the B+ tree store it gives up at once where
  a sample of the POS index says that the predicate's subjects start behind
  more others than the list is worth, and remembers where they start.
- **The candidate set that a query lists from the store is kept for the next
  query** (the *listed* seeds of the VS-tree policy, on a database on disk in
  both query modes): the entities with the same predicate bits are the same
  until a triple changes. Warm `ASK`, `EXISTS` and `LIMIT` queries over joins,
  and joins of a few rows, spent most of their time on listing them again.
  Which variables get a seed, the sets, the plans, the order of solutions and
  the counters of `query::vs_stats()` are as before.
  - Stream: in the list cache, with 16 MiB of their own beside the 32 MiB of
    the posting lists, so that no list has to make room for a set. Not while a
    transaction holds changes, and not a set made while a read failed.
  - Materialize: beside the in-memory indexes, at most 32 MiB; any change of
    a triple drops them.
- **The list cache of the on-disk store drops what was asked for least
  recently**, not what was read first.
- No order changes: every solution order, also without `ORDER BY`, is that of
  the base.
- A damaged page that such a scan used to read, and no longer reads, no longer
  fails that query.
- API, additions only: provided methods
  `TripleSource::for_each_so_by_p_early`, `for_each_triple_early` (with the
  struct `EarlyReader`) and `listed_entities`. A `TripleSource` that wraps
  another one should forward them; without them it is read as before.
- Tests: walks against lists at every place where one turns into the other,
  with and without a transaction's changes, the accounts, the cache's
  order, the kept sets after every kind of change; page reads of the first
  query on a database just opened; `tests/stream_scan.rs` hands the early
  scans through to the stores.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10: early scans walk, then list; the VS-tree policy's
  *listed* seeds are kept by the store (the counters count them as listed all
  the same).
- `docs/STORAGE_BACKEND.md`, "惰性全扫描": with a reader that may stop, a walk
  over the subjects comes first (`store::list_account`), on both on-disk
  stores. The list of what a Stream database keeps in memory: up to 16 MiB of
  candidate sets beside the 32 MiB of posting lists, and the least recently
  used goes first.
- `docs/REFACTOR_BACKLOG.md`: K.3, second item (a lazy `so_by_p` on Stream):
  done. K.1, second item (`ASK` pays the listing of its seed): the listing is
  paid once until the store changes; the walk without a seed was not built,
  see below.
- `docs/DEPLOY.md`:
  - Memory: Materialize holds up to 32 MiB of candidate sets per database
    beside its indexes (none for named graphs, which have no VS-tree). Stream
    holds up to 16 MiB of them beside the 32 MiB of posting lists; its peak
    over the kit's queries was lower than before.
  - RocksDB on a store larger than the page cache: files are opened without
    the advice of random reads since `r3-load`; measured on such a store now
    (below), it is as fast as with it, and reads more bytes from the device.
    A setting of its own does not seem worth having.
- Where the docs tell implementors of `TripleSource` what to provide: the
  three methods above.

## Measured numbers

IMDb kit, `gserver` release builds of base (waves 1 and 2, cc29b90) and branch
by the same compiler (1.89, `rocksdb`), query cache off. Processor time of the
server in ms, since other jobs kept the 4-vCPU machine loaded (load average 7
to 17); every query on servers of its own with the files in the page cache;
first run / median of the five after it, the best of three alternating rounds,
base → branch. RocksDB has no VS-tree.

| query | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|
| a04 | 57 / 40 → 0.23 / 0.04 | 0.12 / 0.04 → 0.15 / 0.03 | 0.27 / 0.07 → 0.29 / 0.04 |
| a02 | 35 / 1.8 → 33 / 0.08 | 23 / 19 → 21 / 0.04 | 0.42 / 0.16 → 0.37 / 0.07 |
| a05 | 25 / 0.08 → 0.39 / 0.08 | 0.18 / 0.05 → 0.22 / 0.07 | 0.34 / 0.16 → 0.49 / 0.20 |
| x02 | 170 / 4.1 → 166 / 0.05 | 0.20 / 0.04 → 0.17 / 0.05 | 0.26 / 0.08 → 0.28 / 0.08 |
| x07 | 25 / 0.57 → 26 / 0.05 | 0.22 / 0.08 → 0.23 / 0.04 | 0.29 / 0.10 → 0.32 / 0.13 |
| x06 | 175 / 8.3 → 164 / 0.14 | 16 / 13 → 19 / 0.06 | 0.39 / 0.13 → 0.46 / 0.08 |
| q06 | 110 / 15 → 115 / 6.5 | 28 / 16 → 28 / 3.1 | 42 / 18 → 43 / 17 |
| q08 | 124 / 11 → 126 / 5.9 | 23 / 16 → 24 / 7.3 | 116 / 52 → 118 / 53 |
| q17 | 301 / 61 → 280 / 42 | 95 / 72 → 84 / 21 | 78 / 50 → 80 / 52 |
| q09 | 11 / 1.1 → 12 / 1.1 | 0.90 / 0.56 → 0.74 / 0.45 | 26 / 27 → 2.6 / 2.2 |
| q16 | 13 / 1.3 → 13 / 1.6 | 0.95 / 0.61 → 0.83 / 0.48 | 19 / 15 → 2.9 / 2.4 |
| `ASK { ?m <title> ?t ; <birthYear> ?y }`, false | 79 / 1.0 → 70 / 0.03 | 6.6 / 3.4 → 5.9 / 0.03 | 792 / 489 → 777 / 548 |
| `ASK { ?a <genre> ?x . ?x <averageRating> ?y }`, false | 23 / 0.27 → 25 / 0.05 | 7.4 / 0.98 → 8.7 / 0.07 | 274 / 420 → 320 / 395 |
| `?s ?p ?o LIMIT 100` | 63 / 53 → 0.54 / 0.17 | 0.22 / 0.14 → 0.24 / 0.07 | 4721 / 4739 → 0.54 / 0.22 |
| the same, `OFFSET 900` | 64 / 45 → 0.80 / 0.34 | 0.32 / 0.23 → 0.38 / 0.25 | 3020 / 2647 → 1.6 / 1.1 |
| `?s <name> ?o LIMIT 5` | 247 / 0.08 → 248 / 0.09 | 0.18 / 0.05 → 0.24 / 0.05 | 0.29 / 0.07 → 0.28 / 0.07 |
| `?s <title> ?o LIMIT 5` | 66 / 0.04 → 0.24 / 0.04 | 0.12 / 0.03 → 0.22 / 0.06 | 0.30 / 0.07 → 0.27 / 0.10 |
| `?s <title> ?o LIMIT 20000` | 89 / 15 → 39 / 27 | 18 / 15 → 21 / 18 | 179 / 158 → 54 / 33 |
| `?m <averageRating> ?r ; <genre> ?g LIMIT 5` | 100 / 4.4 → 81 / 0.04 | 13 / 12 → 15 / 0.09 | 0.32 / 0.05 → 0.33 / 0.05 |
| three patterns over two joins, `LIMIT 20` | 335 / 11 → 337 / 0.07 | 175 / 157 → 188 / 0.12 | 0.49 / 0.11 → 0.66 / 0.24 |

- Kit queries not in the table, all answers equal to the kit's: no change
  outside the noise on the three layouts. The snapshot layout uses none of
  this.
- **All 38 kit queries in turn on one server, five rounds, on Stream** (more
  lists than the cache holds), two servers each, processor time of the rounds
  in ms: base 2,091 1,719 1,865 1,733 1,716 and 1,983 1,666 1,643 1,704 1,481;
  branch 1,736 1,021 1,220 941 916 and 1,790 964 954 802 800. None of the
  queries got slower outside the noise; peak memory of the server 292 → 233
  MiB.
- **Why the sets have a budget of their own, and the order is a plain one**:
  with sets and lists in one budget, and what saves the most work kept
  longest, a query whose two pair lists nearly fill it (q07) lost one of them
  to its sets and to the subject lists those were made of, and stayed at 370
  ms, warm, for 45 to 50 on the base and now. With 8 MiB for the sets q17 took
  180 to 220 ms in the series, with 16 or 32 it takes 45.
- What a query costs first moves between queries of such a series: where the
  first run of one used to read a whole list that the next one found in the
  cache, now the next one reads it (x07 after a05: 25 and 0.2 → 0.4 and 14).
- **The worst case of a walk is one that ends in the list after all.** First
  run of `?s <p> ?o OFFSET n LIMIT 1` on Stream, for four predicates of 0.2 to 3
  million pairs and n from 2 to 36 % of them: 0.17 to 1.39 times the base's,
  and the first four runs together 0.47 to 1.29 times. A `LIMIT` of a few per
  cent of a predicate is walked until the walks have cost the list, and then
  buys it: ten runs of a `LIMIT 20000`, ms, 97 19 18 20 16 15 15 17 20 18 → 41
  26 28 25 91 18 18 17 17 17, together 254 → 296. That is the shape that loses
  most; the bound is twice the first run.
- **A write before every query**, 250,000 subjects of synthetic data: `OFFSET n
  LIMIT 1` with n at 20 and 90 % of a predicate, and an `ASK` that is false over
  the third of the subjects that has another; mean processor time of 16
  queries, ms: Stream, where a walk is made again after each write, 16 → 18, 36
  → 37 and 46 → 48; RocksDB 44 → 38, 60 → 52 and 26 → 29 (41 → 61 at 20 % when a
  write made up for the losses). A `LIMIT 5` on Stream 11 → 0.
- RocksDB, `OFFSET n LIMIT 1` with n from 1 to 8.5 % of the pairs, six
  predicates: walks took 6 to 60 % of the time of the list. Past the budget the
  scans cost what they did, but for one in about four.
- An `EXISTS` that is false for every outer row over a large predicate:
  Stream 733 → 762 ms, RocksDB 14.3 → 14.2 s, no difference outside the noise.
- **RocksDB with a cold page cache** (files dropped from it before each run, a
  new server each time, three runs, median ms; with the advice of random
  reads / without): q09 7.7 / 4.7, q16 3.9 / 4.5, a `LIMIT 20000` 98 / 74, against
  36 / 61, 40 / 35 and 260 / 224 with the 64 subjects of before; `?s ?p ?o
  LIMIT 100` 1.9 / 1.3 against 4,700 / 5,150.
- The same for walks that end in the list, first runs, base → branch: an `ASK`
  that is false over a predicate that few, scattered subjects have 53 to 185 →
  83 to 162 ms, 1 → 2 MiB read from the device (36 MiB when the blocks were
  not counted), over another one 199 to 228 → 158 to 203 ms, 2 → 5 MiB (13);
  over `<name>` 3.3 → 2.9 to 4.0 s, 23 → 30 MiB. The runs after it: no
  difference outside the noise, with a block cache of 16 MiB either.
- **Scattered look-ups** (all triples of random subjects) on the same store,
  about 1 GB, with a block cache of 32 MiB and a cold start, without the
  advice / with it, two alternating rounds:

  | memory left for the page cache | time, s | read from the device, MiB |
  |---|---|---|
  | all the store, 20,000 look-ups | 2.2 3.8 / 2.4 2.8 | 106 / 79 |
  | about 200 MB, 60,000 look-ups | 3.2 3.3 / 4.6 5.0 | 156 / 136 |
  | about 100 MB (a fraction of the blocks used), 100,000 look-ups | 7.8 8.6 / 7.7 8.4 | 456 / 275 |

  So `advise_random_on_open = false` stays. The device is a virtual SSD; where
  bandwidth is what is short, the last row would favour the advice.
- 22,000 random queries (`ASK`, `LIMIT` / `OFFSET`, `EXISTS`, `OPTIONAL`,
  counts, top-k) on random data, with random updates in between, on Stream,
  Materialize and RocksDB: the bodies of base and branch are the same, byte
  for byte. So they are for some 80,000 more of other generators, with
  transactions, named graphs, blank nodes, `NaN`, `GROUP BY` / `HAVING`, `MINUS`,
  sub-queries and trailing `VALUES`.

## Requests/Not yet

- **`ASK` and `EXISTS` without the seed first** (a walk of up to 8,192 units
  before the seed is listed) was weighed and left out. Warm runs have
  nothing left to gain: a02 takes less than 0.1 ms in both modes, a false `ASK`
  over two large predicates the same. It would spare part of the first run
  after each change of the store (a02: 33 ms on Stream and 21 on Materialize
  now; 12 to 22 and 0.3 were left with the prototype of the design), for a
  second way to prepare a BGP (its plans cached apart from the others), a work
  budget through the executor, one more outcome of the VS-tree policy, and up
  to 0.5 ms more for every first `ASK` that is false. Worth another look for a
  service that writes before every `ASK`.
- The listing itself is not faster: a write empties the list cache as a
  whole, so on Stream the first query after it lists its seeds again.
- What a subject of a walk is valued at (`WALK_SEEK_COST` of `backend::rocks`,
  the constants of `kvstore::store`) was measured with the files in memory. A
  block that has to be read is charged like the pairs in one of the list's, on
  both stores; but a walk reads its blocks here and there, a list in a row, so
  that on a device with slow seeks a walk in vain may take more than the price
  it is charged: once, as the loss is remembered on RocksDB, and the list kept
  on Stream.
- On Stream the sum of the walks starts again with every write, so a workload
  that writes before each query may pay for a walk and for the list every
  time: measured above.
- A scan of `?s ?p ?o` walks only its first long predicate.
