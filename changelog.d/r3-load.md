# r3-load — faster N-Triples loading, substring index build and cold RocksDB reads

## Changelog

No answer, order of solutions, file format, option or public API changes.

- **Building a store from N-Triples takes 40 to 60 % of the time it took**
  (measured with `gbuild`; `gadd` and the server's file loads read through
  the same reader). A statement in the plainest N-Triples form — absolute
  terms written out, no escape, no blank node, on one line, up to its `.` —
  is taken from the read buffer whole instead of character by character.
  Everything else, valid or not, is left to the general reader, which stays
  the only definition of the language and words every error. The shortcut
  works for such statements in Turtle and TriG files too (outside graph
  blocks, without a base IRI). Where statements are of both kinds, most
  plain ones are still taken; a document without any is looked at less and
  less often and is read in the same time as before.
- **All reads of the Turtle reader go through one function**, which records
  the end of the input and an I/O error once for both ways of reading, so a
  source that fails once and then reports its end cannot pass for a complete
  document.
- **The first substring filter after an open answers in about half the
  time** (`CONTAINS`, `STRSTARTS`, `STRENDS`, `REGEX` without
  metacharacters; in-memory dictionaries). It builds a trigram index of the
  dictionary; the build now collects the postings in a table indexed by the
  trigram's bytes and reads the text of most terms in their dictionary keys,
  instead of a hash-map look-up for every byte and up to three string copies
  for every term. The index is the same, list for list, and the build can
  still be cancelled at the same places.
- **RocksDB stores are opened without the "random reads" advice for table
  files**, so the kernel's read-ahead works. The first join-heavy queries
  after a start with a cold page cache take a third to two fifths of the time.
  Queries whose pages are in memory do not change.
- The build of the index of a small dictionary (up to some thousand terms)
  whose strings are random characters takes up to a quarter longer, at most
  a few tenths of a millisecond; with ordinary text it is faster at every
  size.
- Tests: the reader with the shortcut on and off over random and damaged
  documents, buffer ends anywhere and a source that fails once at every
  offset (`src/parser/stream_tests/plain.rs`); the index of random
  dictionaries against its definition, and a bound on the allocations of a
  build (`tests/string_index_build_work.rs`); the RocksDB options file
  records the open option (`tests/rocksdb_checkpoint_resources.rs`).

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, the RocksDB notes: "Table files are opened without
  RocksDB's `advise_random_on_open`, so the kernel reads ahead as the block
  device's `read_ahead_kb` says. This makes the first queries after a start
  much faster when the page cache is cold. It was measured on a store that
  fits in memory. For a store much larger than memory whose queries make
  scattered look-ups it was not measured: the pages read ahead push others out
  of the page cache there. If such a server reads much more from the device
  than its queries need, lower `read_ahead_kb` of that device."
- `docs/DESIGN.md`, the paragraph on the trigram index for `CONTAINS` /
  `STRSTARTS` / `STRENDS` / `REGEX`: its build walks the dictionary once in id
  order and collects the postings in a two-level table over the trigram's
  three bytes; the hash map is filled at the end.
- `docs/BENCHMARKS.md`: load times change; see below.

## Measured numbers

IMDb kit, 4 virtual CPUs, **other builds and measurements running on the
machine most of the time** (load 1 to 11, given below where it matters). Base:
the binaries of f7e9943 (same code as the base commit); both sides Rust 1.89,
release, `--features rocksdb`.

Full builds of the kit's N-Triples file with `gbuild`, one run per side and
row:

| | base | branch | peak RSS |
|---|---|---|---|
| `--disk` | 64.4 s (parse and encode 55.6 s) | 25.5 s (17.4 s) | 694 / 686 MiB |
| `--disk`, load 9 to 10 | 89.7 s (75.6 s) | 44.1 s (32.4 s) | 687 / 686 MiB |
| `--disk`, load 8 to 11, final code | 99.7 s (87.5 s) | 47.5 s (34.8 s) | 686 / 686 MiB |
| snapshot | 126.6 s | 73.3 s | 2720 / 2718 MiB |

The other rows were measured before the last changes to the reader (when it
tries the shortcut, and how it decodes characters of several bytes), which
leave the instructions for plain statements as they were.

The store files are byte-identical to the kit's on both sides (`meta.bin` of
the snapshot holds the database's name and differs for that reason on both).

The reader alone, on synthetic documents of 60 000 statements read through
a 64 KiB buffer (base and branch in one process, both Rust 1.99.1;
instructions from callgrind, time as the least of 15 alternating runs, load
about 9):

| document | instructions, base | branch | time, branch / base |
|---|---|---|---|
| plain N-Triples | 716 M | 116 M | 0.18 |
| every tenth statement with an escape, random order | | | 0.29 |
| every other one | 734 M | 449 M | 0.67 |
| three in four | 743 M | 612 M | 0.88 |
| nine in ten | | | 1.02 |
| blank node subjects | 647 M | 641 M | 1.03 |
| prefixed names | 677 M | 671 M | 1.04 |
| `;` lists | 1 012 M | 1 001 M | 1.04 |
| `;` lists of Chinese text | | | 1.04 |
| plain statements inside TriG graph blocks | | | 1.01 |

The documents the shortcut has nothing for take one percent fewer
instructions; over the builds compared, with small changes elsewhere in the
reader, their times moved between 0.99 and 1.07, so the last rows say "no
change" and not more. A regular document of eight statements with an escape
for each plain one, the worst found, stood at 1.03 to 1.06.

First q18 after a start, snapshot layout (`devcheck.py`, alternating):
base 5.4 s and 4.6 s, branch 2.8 s and 1.7 s; warm medians 72 to 98 ms on
both sides; server peak RSS 3421 / 3417 MiB. Again with the final code at
load 8 to 11: base 7.9 s and 7.1 s, branch 3.1 s and 2.6 s.

The index build alone, in one process on the kit's dictionary, four runs per
side, interleaved, load 7 to 11: base 3.8 to 4.7 s, branch 1.7 to 2.5 s; peak
RSS 1452 / 1434 MiB. A digest over all its lists is the same on both sides.

The same build on synthetic dictionaries, branch / base, least of 15
alternating runs (5 for the largest):

| terms | labels of words and a number | random ASCII letters | random Chinese characters |
|---|---|---|---|
| 64 | 0.64 | 1.04 | 1.12 |
| 1 000 | 0.62 | 1.27 (1.1 ms instead of 0.9 ms) | 1.10 |
| 5 000 | 0.45 | 1.05 | 1.01 |
| 50 000 | 0.34 | 0.71 | 0.72 |
| 500 000 | 0.39 | 0.57 | 0.49 |

Cold RocksDB: page cache dropped before each run, a fresh server, two runs
per side, alternating, load 1 to 4; every answer checked:

| query | base, first run | branch, first run | device reads |
|---|---|---|---|
| q06 | 1229, 1104 ms | 425, 369 ms | 14 600 / 1 100 |
| q07 | 2475, 2258 ms | 923, 884 ms | 25 600 / 1 000 |
| q17 | 1513, 1368 ms | 629, 542 ms | 16 800 / 2 700 |
| q05 | 97, 108 ms | 76, 73 ms | 800 / 450 |
| q02 | 20, 25 ms | 22, 25 ms | 190 / 120 |
| q04 | 43, 35 ms | 54, 41 ms | 260 / 260 |
| q01 | 6, 7 ms | 3, 2 ms | 40 / 30 |
| q14 | 1295, 1265 ms | 1085, 1000 ms | 530 / 540 |
| x06 | 1151, 1009 ms | 1054, 1152 ms | 580 / 530 |

Again with the final code at load 12 to 14: q06 1901, 1653 to 462, 472 ms;
q07 3243, 3769 to 1119, 1084 ms. The small queries, medians of 8 or 9
alternating runs per side at load 12 to 15: q02 20 to 18 ms, q04 37 to 28 ms,
q05 97 to 67 ms.

Bytes read from the device: at most one fifth more for the large queries,
about twice as many for q02 and q05, which cost them no time.

All kit queries with the branch on the snapshot and the RocksDB layout: every
checked answer is the expected one.

## Requests/Not yet

- **Not done: building the substring index on several threads.** A prototype
  (two passes over id ranges: count, then fill lists of exact size) on the
  kit's dictionary, in the interleaved runs above: 1.2 to 1.3 s with two
  threads, 1.1 to 1.4 s with three, 1.2 to 1.3 s with four, against 1.7 to
  2.5 s for the committed build on one. At load 2 to 4 it was no faster (1.1 to
  1.2 s with two threads, 1.2 to 2.0 s with three or four), and lists per range
  joined afterwards took 1.3 to 1.7 s at load 10. So threads would save about
  0.6 s once per open on a dictionary of about 7 million terms, and need a
  process-wide thread limit and a hand-over of cancellation and panics. That
  did not seem worth it; the table alone brought about 2.4 of the 3 s there
  were to gain. (The prototype's peak RSS was 85 MiB below the committed
  build's, because its lists are never grown.) No process-wide limit for load
  threads exists yet; whoever adds the first such threads must add it.
- Not measured: RocksDB with a store larger than memory and scattered
  look-ups (see the note for DEPLOY.md).
- The line reader in `parser::nquads` (`.nq` files, and input declared to be
  N-Triples) did not get the shortcut: `.nt` files are read by the Turtle
  reader.
- Older than this change, and left alone: an error text that quotes invalid
  UTF-8 shows one or two U+FFFD for a damaged sequence, depending on whether
  the read buffer ends inside it.
