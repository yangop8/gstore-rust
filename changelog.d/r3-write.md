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
  triple store, named graphs and VS-tree, by the opening thread and up to
  three more. While four threads are loading in the whole process, the opening
  ones included, no more are started, however many databases a server opens at
  once; an open that finds no place left, or a machine with one core, decodes
  the members one after the other. A snapshot with less than 64 MiB beside its
  largest member starts no thread. Of several unreadable members the same one
  is reported as before.
- **The snapshot decoder reads integers from its buffer in place**, which the
  compiler used to decide anew in every build: 6 % fewer instructions for an
  open, and no longer 28 % more when it decides otherwise.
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
  snapshot database with more than 64 MiB beside its largest file uses up to
  four threads. A process that opens several databases at the same time starts
  no more threads while four are loading, the opening ones included. There is
  no setting for it. The peak memory of an
  open grows by about 10 MiB, now and then by up to 80 MiB on a database that
  takes 2.5 GiB (the allocator's areas of the additional threads)."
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

The warm snapshot open gains only from cores that are free. In one process,
with three of the four cores taken by others: base 4.73 s (median of 12,
quartiles 4.58 and 5.15), branch 4.61 s (of 48, 3.72 and 5.03). With the
measured process at a higher priority than the others (`nice -n -10`), eight
pairs: 6.62 s and 5.21 s, the branch ahead in every pair. It takes 6 % more
CPU time.

Snapshots of a synthetic data set, in one process, milliseconds, least and
median: 100 000 entities (below the bound, no thread) 125 / 139 and 121 / 128;
300 000 (70 MiB beside the largest member) 243 / 253–309 and 192–195 / 229–245;
one million (245 MiB, three threads) 1151 / 1245 and 908 / 1110. A database of three triples
opens with the same number of instructions (4.53 M for the whole `gquery`) and
four more `stat` calls.

A bulk load of synthetic triples, branch / base: 0.62 to 0.82 with 20
predicates in random order, from 1000 triples up; 1.0 for ascending input, one
predicate, a predicate for each triple, large ids, and fewer triples.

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
