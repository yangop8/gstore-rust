# r3-write — B+ tree writes in place, bulk loads that sort once, snapshots decoded side by side

## Changelog

- **An insert or delete changes the entry in its leaf's page.** On-disk
  databases used to take the whole leaf apart into one allocation per entry
  and to write all of it back for every triple and every index. Now the entry
  is moved into, out of or over in a copy of the page, and so is the entry an
  underfull leaf borrows from its neighbour; only splits and merges still
  parse the nodes they touch. The files are the same to the byte, and so is
  what is logged for recovery. `gadd` of 30 000 statements takes a quarter to
  a third of the time, `gsub` a seventh to a half, and requests that insert or
  delete 1000 triples about a third in both disk modes. For a request of one
  triple the `fsync` of its commit stays what counts.
- **A write to a damaged leaf is an error** ("corrupt B+ tree page: ...") that
  leaves the file as it was. It used to panic. A leaf whose entries do not
  have the size its index declares is refused as well, instead of being
  written back as if it were sound.
- **Opening an on-disk database in Materialize mode (the default) and other
  bulk loads into an empty store sort once instead of three times.** The
  triples are sorted by subject; the object index comes from a radix sort of
  that order, and the lists of each predicate are dealt out of the two
  indexes. Data with many predicates (fewer than 16 triples for each id up to
  the largest predicate id) and data that arrives in predicate order are
  sorted as before.
- **The members of a large snapshot are decoded side by side**: dictionary,
  triple store, named graphs and VS-tree, the largest by the opening thread
  and the others by one to three more: as many as it takes that none has more
  than a third more to do than the opening thread. There is one limit for the
  process, not one for each open: no thread is started while four are decoding
  large snapshots, the opening ones included, so a server never runs more than
  three such threads however many databases it opens at once. (Opens of small
  snapshots and of the other layouts, one thread each, are not counted.) An
  open that finds no place left, or a machine with one core, decodes the
  members one after the other. A snapshot with less than 64 MiB beside its
  largest member starts no thread. Of several unreadable members the same one
  is reported as before.
- **The snapshot decoder reads integers from its buffer in place.** With the
  standard reader that depended on the compiler, build by build: 6 % fewer
  instructions for an open than before this change, and 28 % more in a build
  that decided against it.
- New test file `tests/update_order_layouts.rs`: updates along the keys,
  against them and at random leave the same data in memory and in both disk
  modes. The B+ tree's unit tests compare every page after every write with
  the one the whole-node code writes.

No change of any result or order, of a file format, a command, an option or a
public API.

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, where the opening of databases is described: "Opening a
  snapshot database with more than 64 MiB beside its largest file uses two to
  four threads, depending on how evenly large its files are. A process that
  opens several of them at the same time starts no more threads while four are
  decoding, the opening ones included. There is no setting for it. The peak
  memory of an open grows by a few per cent at most. With three or four
  threads a process that opens and closes such a database again and again can
  keep more freed memory than before (the allocator's areas of the additional
  threads)."
- `docs/DEPLOY.md`, damaged databases: an update that would write a damaged
  page of an index fails with "corrupt B+ tree page: ..." and changes nothing.
- `docs/STORAGE_BACKEND.md`, the B+ tree: single inserts and deletes edit the
  leaf's page; a page is always what serializing its entries gives (packed in
  key order, zeros behind them), whichever way wrote it.
- `docs/DESIGN.md` §4, the in-memory store: `bulk_load` into an empty store
  sorts once and deals the predicate lists out.
- `docs/REFACTOR_BACKLOG.md`, G5, "Materialize 的删除开销": the second of the
  two follow-ups named there, editing the leaf in place without allocations,
  is done. The first, one parse of each leaf for a sorted batch, is not needed
  for its reason any more.
- `docs/BENCHMARKS.md` §10: opens in Materialize mode and update times change;
  see below.

## Measured numbers

4 virtual CPUs, **other builds and measurements running on the machine all the
time** (load 7 to 14). Base: 8acbc12; both sides Rust 1.89, release,
`--features rocksdb`; runs of the two sides alternate. "Synthetic" is a
generated store of 1.35 M triples in 12 predicates.

Updates, on-disk database, wall seconds (CPU seconds), medians of three runs.
The files of both sides were compared after each and are equal:

| synthetic store | base | branch |
|---|---|---|
| `gadd`, 30 000 lines, random keys | 4.80 (3.58) | 1.28 (0.81) |
| `gsub` of the same | 8.58 (7.24) | 1.31 (0.87) |
| `gadd`, 30 000 lines, ascending keys | 3.62 (3.19) | 1.18 (0.72) |
| `gsub` of the same | 6.57 | 1.24 |
| `gsub`, 30 000 stored triples at random | 6.58 (4.39) | 3.15 (1.44) |
| `gsub`, 30 000 stored triples side by side | 5.03 (3.67) | 1.50 (0.75) |
| Stream, 20 × `INSERT DATA` of 1000, random / ascending | 3.63 / 3.22 | 1.32 / 1.14 |
| Stream, 20 × `DELETE DATA` of 1000 | 6.50 / 5.15 | 2.35 / 1.38 |
| Stream, 600 × `INSERT DATA` of 1 | 2.65 / 2.73 | 2.58 / 2.62 |
| Stream, 600 × `DELETE DATA` of 1 | 2.78 / 2.76 | 2.52 / 2.66 |
| Materialize, 20 × `INSERT DATA` of 1000 | 3.39 / 2.25 | 1.26 / 0.84 |
| Materialize, 20 × `DELETE DATA` of 1000 | 6.03 / 4.90 | 2.38 / 1.56 |
| Materialize, 600 × `INSERT DATA` of 1 | 2.85 / 2.62 | 3.22 / 2.64 |
| Materialize, 600 × `DELETE DATA` of 1 | 2.42 / 2.92 | 2.49 / 2.71 |

The requests of one triple are 600 commits, whose `fsync`s vary more than the
two sides differ; their CPU time falls by 10 to 34 % in every one of these
rows (0.49 to 0.43 s in the first of Materialize).

The same 30 000 synthetic lines on a copy of the IMDb kit's database: `gadd`
4.0 s and 1.25 s, `gsub` 10.5 s and 0.89 s.

The tree alone, microseconds for each operation: inserts at random 17 to 24
and 1.1, deletes 28 to 32 and 1.0 to 1.8. The worst shape is entries that fill
a page, where every insert splits: 13 to 20 and 10 to 13. No pattern
tried is slower.

Opens of the IMDb kit's databases (server start until `/status` answers),
seconds; peak memory of base / branch:

| | base | branch | peak RSS, MiB |
|---|---|---|---|
| Materialize, warm | 9.2 7.7 7.7 | 5.6 5.4 5.0 | 2099 / 2089 |
| Materialize, cold page cache | 8.5 9.5 | 6.7 6.8 | 2099 / 2089 |
| snapshot, cold page cache | 7.2 7.4 7.3 6.7 | 6.2 6.6 6.2 5.9 | 2531 / 2539 |
| snapshot, warm | 7.3 5.1 5.6 5.1 5.1 5.4 5.2 | 6.0 5.5 5.3 5.6 5.7 5.8 5.2 | 2531 / 2540 |
| RocksDB, warm (same code: noise) | 4.3 4.3 | 3.2 3.3 | 1038 / 1037 |

The snapshot rows were measured while three threads were started beside the
opening one whatever the sizes of the members. The final rule starts one for
this database, which is as fast and keeps less memory. In one process at
`nice -n -10`, five opens each in turn, median seconds: base 5.6, three threads
4.2, one thread 4.2. Highest resident memory of a process that opens and closes
the database 4 to 9 times, MiB:

| | base | three threads | one thread |
|---|---|---|---|
| first open | 2524 | 2533 | 2524 |
| all opens on one thread | 2600 | 3114 | 2590 |
| each open on a new thread | 2993 | 3289 | 2830 |

The gain needs cores that are free: at the normal priority on the loaded
machine the medians of the two sides were within 0.1 s of each other. The open
takes about 6 % more CPU time.

Snapshots of a synthetic data set, in one process, milliseconds, least and
median, base and branch: 100 000 entities (below the bound, no thread)
125 / 139 and 121 / 128; before the final rule for the number of threads,
300 000 entities (70 MiB beside the largest member) 243 / 253–309 and
192–195 / 229–245, one million (245 MiB) 1151 / 1245 and 908 / 1110. Another
data set of 600 000 entities (150 MiB, two threads beside the opening one by
the final rule) on the loaded machine: 580 / 620 and 440 / 610, with a peak of
376 and 396 MiB. A database of one or three triples opens with the same number
of instructions within 1 % and four more `stat` calls.

A bulk load of synthetic triples, branch / base: 0.62 to 0.82 with 20
predicates in random order, from 1000 triples up; 1.0 for ascending input, one
predicate, a predicate for each triple, large ids, and fewer triples. The worst
shape is one that a comparison sort passes over once: objects that descend with
ascending subjects were 1.3 times slower and are left to that sort now.

`devcheck.py --all` on the snapshot layout and on disk in both modes: all 38
answers as expected.

## Requests/Not yet

- **A second sorting thread for the bulk load** was tried and left out: no
  gain on the kit, and 330 to 540 MiB more at the peak.
- **The substring index built by several threads** is not done. The limit for
  loading threads exists now (`db::load_threads`), but the build runs inside a
  query, so its threads would have to follow the query's cancellation, and it
  saves about 0.6 s once for each open, on a machine with free cores only.
- **The dictionary beside the scan in a Materialize open** was not part of this
  package. The dictionary is most of what is left of such an open, so this is
  the next thing to try there; `LoadThreads::run` fits it as it is.
- The warm snapshot open should be measured again on a quiet machine, for the
  tables of `docs/BENCHMARKS.md`.
- Not measured: a snapshot opened with a cold page cache from a rotating disk,
  where members read at the same time make the heads move between the files.
