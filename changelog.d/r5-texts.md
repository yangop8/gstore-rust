# r5-texts — FILTERs on texts in Stream mode

## Changelog

- **Faster FILTERs on texts in Stream mode** (`CONTAINS`, `STRSTARTS`,
  `STRENDS`, `REGEX`, `IN` and comparisons with constants, on one variable).
  Two changes, neither of which needs the same query again:
  - the terms of up to 1,024 solutions are asked of the dictionary together
    instead of one after the other (`src/query/term_batch.rs`,
    `DiskTermSource::visit_texts`): look-ups in the string cache are grouped,
    and what is not cached is read in the order of the pages;
  - the dictionary remembers eight bytes of each text that such a FILTER has
    read (`src/dict/text_marks.rs`): which pairs of letters are in it. For most
    texts that do not hold a constant this is the answer, without the string,
    **whatever constant, function or predicate** the texts were read for. A
    pass over all texts of a predicate notes them from the second time on; one
    that happens once costs what it did.
- `!CONTAINS(…)`, `!STRSTARTS(…)`, `!STRENDS(…)` and `!REGEX(…)` are tested on
  the dictionary's string like the functions themselves (every layout); they were
  evaluated as expressions, with a term built for each solution. `<`, `<=`, `>`
  and `>=` with a string constant no longer copy the string.
- Trade-offs:
  - the marks take an eighth of the room for strings in `dict_cache_mb` (8 of
    64 MiB by default); the total is as before;
  - strings that a mark rules out are not cached any more. A later query that
    needs them all for something else reads them from their pages, once;
  - the second pass over all texts of a predicate notes the marks and takes a
    fifth to two fifths longer; from the third on it is faster.
- The order of solutions does not change, with `ORDER BY` or without.
- API: `DiskTermSource` has two new methods with defaults, `visit_texts` and
  `text_marks`; `gstore::dict` exports `TextMarks` and `TextSieve`; `EvalStats`
  has `batched_checks` and `texts_spared`.
- Tests: `tests/dt_term_batches.rs` (random queries and data with a fixed seed,
  against the path without the rules and a database in memory, in and after a
  transaction, with ids that are used again; work counters), and unit tests of
  the marks, the grouped look-ups and what is read off a pattern.

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, "Memory a database keeps for its queries", the row
  "Dictionary strings and ids": "80 MiB, an eighth of the part for strings
  (8 MiB) as marks of texts read by FILTERs; no marks where that eighth is less
  than 512 KiB". Setting and total are unchanged; "Dropped by": "use of other
  terms; freeing a term" holds for the marks too.
- `README.md`, the row `dict_cache_mb`: "four fifths id → term" now includes the
  marks (an eighth of them).
- `docs/STORAGE_BACKEND.md`, `dict_cache_mb`: the same; the contract of
  `DiskTermSource`: `visit_texts` may leave out a text that the sieve is not for,
  hands strings out in any order, and returns of how many ids it was told so
  without their strings.
- `docs/DESIGN.md` §10, pushed FILTERs: out of core, the materializing pipeline
  tests one conjunct after the other on a batch of rows. A conjunct with a `!` of
  a text function is compiled, but never makes the evaluator test all objects of a
  predicate first: most texts pass it.

## Measured numbers

Base 56131e3 against this branch, alternately in one session; four vCPUs shared
with other jobs (load 6 to 15), so single wall times of short queries swing by a
factor of two and more, both ways; instructions do not. The IMDb kit (not in this
repository), result cache off, Stream mode unless said otherwise. Every answer was
the same.

| What | Base | Branch |
|---|---|---|
| q18, server, settled, all kit queries in turn (2 × 6 rounds) | 40.9 ms | 21.0 ms |
| q18, server, first run / settled alone (3 runs of the kit) | 126 / 37.0 ms | 123 / 18.9 ms |
| q18, instructions, settled | 164 M | 121 M |
| all 38 kit queries, sum of the medians in turn | 194 ms | 181 ms |
| resident memory of the server after that | 162–165 MiB | 165–166 MiB |
| resident memory after the kit, each query 8 times | 175 MiB | 176–178 MiB |

In turn, no other kit query changed by more than both 15 % and 0.2 ms. Of twelve
kit queries the settled instructions are the same within about 1 % on the
snapshot layout, in Materialize mode and on RocksDB (x01: 2 and 6 % fewer on two of
them), and so are they in Stream mode except for q18. First runs in Stream mode,
instructions: q18 834 → 788 M; q05, q06, q08, q14 and q17 between −0.4 and +1.7 %.

By shape, in process, settled minimum of 3 × 7 runs (first run in brackets):

| Shape | Base | Branch |
|---|---|---|
| `CONTAINS` on some ten thousand rows of a year range | 45 (47) ms | 22 (33) ms |
| the same with `LCASE` | 48 (52) ms | 25 (50) ms |
| the same with a `REGEX` | 46 (51) ms | 21 (28) ms |
| the same with one letter: no use of the marks | 46 (60) ms | 31 (37) ms |
| `COUNT`, `CONTAINS` on all of about a million texts | 145 (178) ms | 23 (178) ms |
| `STRSTARTS` on all of them, texts read before | 131 (136) ms | 8 (18) ms |
| `STRENDS` on some million texts, more than there are marks | 469 (560) ms | 367 (608) ms |
| `!CONTAINS` with a year range | 121 (147) ms | 47 (79) ms |
| a range of strings | 57 (**62**) ms | 38 (**135**) ms |

- The last line's first run is slower because the queries before it no longer
  left the strings in the cache.
- Passes over all texts of a predicate in a new process, runs 1 / 2 / 3, medians
  of five: about a million texts 335 / 296 / 299 → 315 / 357 / 224 ms; some million
  566 / 465 / 453 → 579 / 656 / 401 ms. The second run notes the marks. In sum
  the branch is ahead from the third run on, and from about the sixth.
- A term freed before each query (synthetic, 200,000 titles): on rows 183 → 146
  ms, passes 54 → 56 ms.
- Texts per entry of the table of marks: with 2.4 they still save a quarter, with
  7 nothing, with 19 they cost a quarter. They are used for passes up to 3.

## Requests/Not yet

- The streaming executor (`LIMIT`, `ASK`, `EXISTS`) tests one row at a time and
  only asks for the mark of each; batches there would read ahead of a reader that
  may stop.
- The first run of a query like q18 is mostly the listing of candidates and the
  look-ups of the pairs, not the texts.
- Sets of start years are read and sorted from several lists: a few milliseconds
  of q18, in `value_sets` / `candidates`.
