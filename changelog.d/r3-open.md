# r3-open — an open of an on-disk database reads its parts side by side, dictionaries with one string per term

## Changelog

- **Opening a large on-disk database in Materialize mode (the default) reads
  the dictionary, the default graph and the named graphs side by side.** The
  longest part is read by the opening thread and the others by one or two more,
  under the limit of the process that holds for large snapshots already: no
  thread is started while four are loading, the opening ones included. An open
  that finds no place left, or a machine with one core, reads the parts one
  after the other. So does the open of a database whose parts, without the
  longest, take less than some 0.1 s: a million terms and triples together, a
  term counted twice. Of several damaged parts the same one is reported as
  before. (A damaged dictionary is reported once the triples have been read as
  well.) Stream mode reads its named graphs as before.
- **Each part of such an open reads the file through a page cache of its own**:
  the triples through that of the database, the dictionary and the named graphs
  through small ones that are dropped afterwards. On one cache the threads wait
  for each other's lock at every page; on a busy machine that made the open
  slower than with one thread. So where the file cannot be opened once more (a
  very old file whose statistics the open has just rebuilt in the cache, no
  descriptor left), one thread reads the parts in turn.
- **A dictionary read from an on-disk or a RocksDB database takes one string for
  each term.** It used to be copied twice, once from the page and once into the
  form the dictionary keeps.
- **The table that finds a term's id is filled in batches**, for every stored
  dictionary (snapshots as well): the places of 64 terms are looked at together
  before they are filled, so that the processor waits for many of them at once
  and not for each in turn.
- **A bulk load counts the triples of each predicate in the array it holds**, no
  longer by a walk over the lists of all subjects, and only checks the order of
  input that is sorted already, where it used to sort it again.
- New tests: `src/db/disk_open_tests.rs` (the same database for every number of
  threads; damaged pages and wrong counts in the header give the error that
  reading the parts in order gives; one thread for a store whose file cannot be
  read beside it) and `tests/alloc_disk_open.rs` (one heap block for each term,
  on disk and in RocksDB).

No change of any result or order, of a file format, a command, an option or a
public API.

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, where the opening of databases is described (the paragraph
  asked for by `r3-write.md` on snapshots): "An on-disk database that is opened
  in Materialize mode uses two threads, seldom three, when it is large (from
  about a million terms and triples beside its longest part: dictionary, default
  graph or named graphs). They count towards the same limit of four loading
  threads for the process. There is no setting for it. The peak memory of a first
  open does not change." `r3-write.md` says there that opens of the other layouts
  take one thread and are not counted: that is true of RocksDB, of Stream mode
  and of small databases now.
- `docs/STORAGE_BACKEND.md`, "磁盘布局的两种查询模式", the Materialize item: the
  dictionary, the default graph and the named graphs are loaded side by side when
  they are large; the dictionary and the named graphs are read through read-only
  handles with page caches of their own (`DiskStore::second_reader`, 256 pages)
  on the file the open has locked.
- `docs/DESIGN.md` §4, the in-memory dictionary: its table is built in batches
  (`IdTable::of`); a stored dictionary is read into the strings it keeps
  (`Dictionary::from_shared`), `Dictionary::from_slots` is for other callers.
- `docs/REFACTOR_BACKLOG.md`: the "dictionary beside the scan" that
  `r3-write.md` lists under "Not yet" is done.
- `docs/BENCHMARKS.md` §10: opens of the on-disk (Materialize) and the RocksDB
  layout change; see below.

## Measured numbers

4 virtual CPUs, **other builds and measurements running on the machine nearly
all the time**. Base: 1571ee5; both sides Rust 1.89, release; runs of the
two sides alternate. "One thread" is the branch without the side by side
reading: what the other steps bring alone. "Raised priority" is a
scheduling group of nice -10, which takes the cores from the other programs.

Opens of the IMDb kit's on-disk database (some 30 million triples and 10 million
terms) in Materialize mode, in process, medians, wall seconds (CPU seconds):

| | base | one thread | branch |
|---|---|---|---|
| warm, load 3 to 4, 7 runs | 4.61 (4.60) | 3.79 (3.79) | 3.02 (4.51) |
| warm, load 10 to 12, 9 runs | 5.16 | 4.41 | 3.65 |
| warm, load 10 to 12, raised priority, 9 runs | 4.73 (4.70) | 3.97 (3.93) | 3.16 (4.63) |
| page cache evicted, load 10 to 14, 5 runs | 7.72 (6.58) | 5.53 (4.65) | 5.22 (4.96) |
| the same, raised priority, 6 runs | 6.57 (6.25) | 5.03 (4.80) | 4.08 (5.86) |

So reading side by side costs about a fifth more CPU time than one thread and
is as much as the base used; on a machine whose cores are all busy it gains
less, 0.3 s in the fourth row.

Where the time of such an open went on the base (warm, one thread): the
dictionary 1.5 to 2.3 s, the scan of the triples 0.35 to 0.5 s, building the
triple maps 2.2 to 2.6 s; this kit has no named graphs. In the dictionary: waiting
for the memory of the id table 12 % of the whole open, the second copy of each
string 10 to 15 %, page reads 8 to 10 %, hashing 4 %.

Peak memory (MiB) of the same database, base / one thread / branch:

| | base | one thread | branch |
|---|---|---|---|
| first open | 2082 | 2081 | 2082 |
| five opens on one thread | 2343 | 2403 | 2360 |
| five opens, each on a new thread | 2916 | 2913 | 2478 |

Generated databases, in process, warm, medians in milliseconds, load 2 to 6:

| | base | one thread | branch |
|---|---|---|---|
| 10 000 entities | 10 | 10 | 10 |
| 100 000 entities (not shared out) | 74 | 51 | 51 |
| 500 000 terms, few triples (not shared out) | 277 | 200 | 195 |
| 300 000 entities | 191 | 174 | 119 |
| 300 000 quads in named graphs | 264 | 226 | 164 |
| 1 000 000 entities | 755 | 611 | 423 |

Worst shapes, whole runs of `gquery` with an empty `ASK`, generated on-disk
databases, median of 7 at load 10 (raised priority), seconds, base and branch:
a million triples with a predicate each 1.14 and 0.84; 1.1 million triples of
half a million terms, just above the threshold, 0.42 and 0.26; two million
triples beside two million quads 2.6 and 2.0. On one core, where the parts are
read in turn, 1.24 and 1.00, 0.49 and 0.34, 3.1 and 2.5; with the page cache
evicted 1.8 and 1.6, 0.72 and 0.64, 3.6 and 3.5. The handle for the second
thread does not load the statistics of the predicates: that saves 6 % of the
instructions of the first of these opens.

A server that loads and unloads the third of these databases again and again
(`/api`, each load on another thread) keeps 2110 to 2170 MiB on the base after
eight to ten rounds and 970 to 1360 MiB on the branch.

Instructions of a whole open (callgrind): a database of a few
triples 146.8 k and 145.6 k, with the same system calls; 1000 entities 7.74 M and
6.48 M; the dictionary of 100 000 entities 346 M and 231 M. The bulk load alone:
1.5 to 4 % fewer.

One page cache for both threads instead of one each: 25 000 waits for the lock
in an open of the kit's database and 2.2 to 2.5 s of system time instead of
1.3 to 1.4 s; at normal priority on the busy machine 6.9 s against 6.3 s with
one thread. With a cache for each part there are no such waits.

RocksDB (`gquery` with an empty `ASK`, the kit's database, median): 4.48 s and
3.26 s, CPU 3.4 s and 2.46 s, peak memory 1037 MiB on both sides. A generated
database of 300 000 entities: 1779 M and 1510 M instructions. The snapshot
layout uses the same table: CPU 9.2 s and 8.2 s for an open of the kit's.

All kit queries give the expected answers on the four layouts. The code of the
queries is the same.

## Requests/Not yet

- Reading the dictionary of a RocksDB database in ranges on several threads.
  Its reading (62 % of the open) and its table (29 % on the base) are both
  long, so there is something to gain, but it needs its own splitting of the key
  range.
- A variant in which the second thread only scans and sorts the triples while
  the opening one reads the dictionary and then builds the maps: 4.72 s
  against 4.51 s of the variant that landed, and slower at normal priority. Left
  out.
- Reading a page of the file into the cache with one copy instead of two: no
  difference to be measured in an open. Left out.
- Not measured: a cold open from a rotating disk, where the two threads make the
  heads move between the parts of the file.
- The threshold (a million terms and triples beside the longest part) comes from
  one machine: 0.1 s of work there.
