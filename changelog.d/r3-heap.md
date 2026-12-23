# r3-heap — A full top-k heap bounds the scan; compiled filter checks; JSON rows without a string per cell

## Changelog
- **Behaviour change (errors), `ORDER BY … LIMIT`:** a solution that can no
  longer be among the `OFFSET + LIMIT` best is dropped before the rest of its
  pattern is evaluated (next item). An error only such a solution would have
  raised is therefore no longer reported: the budget of property-path copies
  walked from each left solution of an `OPTIONAL`, or a failing or denied
  `SERVICE` inside an `EXISTS` of a FILTER above. This is what a `LIMIT` that
  stops early already does. The rows and their order never change.
- `ORDER BY … LIMIT` over a join is much faster when its first key depends on
  one variable (new module `src/query/key_bound.rs`; streaming executor, all
  layouts). Once the heap of the `k = OFFSET + LIMIT` best solutions is full,
  the first key of the worst one kept is a bound: a partial solution that
  binds the key's variable to something strictly worse is dropped at that
  step, before the later joins are paid for. No statistic and no order
  contract of the store is used.
  - The first key may be the variable, an expression of one variable, or a
    SELECT alias or `BIND` that leads to one, also over several of them. Ties
    of the first key, unbound keys, NaN, values of mixed kinds, `DESC`,
    `OFFSET`, `DISTINCT` and uncommitted data of a transaction are covered.
  - The bound reaches BGPs (left-deep and bushy plans), FILTER, `BIND`, both
    branches of `UNION`, `GRAPH`, the left side of `OPTIONAL` and `MINUS`, and
    the rows the first operand of a group supplies. It is never used on a
    right side, in `EXISTS`, in a property path or in a sub-SELECT (which has
    its own when it ends in `ORDER BY … LIMIT` itself).
  - There is no bound when the query has an expression whose evaluation could
    be observed for a dropped row (`RAND`, `UUID`, `BNODE`, a user function, an
    `EXISTS` in a key, …), or when the key's variable holds predicates.
  - It is checked after the FILTER conjuncts pushed to the same step, so a row
    a FILTER drops costs no look at its sort key.
  - The check stops where it does not pay: after each 1,024 checks of which
    fewer than a quarter dropped a row it pauses for 8,192 rows, then twice as
    many each time. A key that is an expression is not checked at all when,
    until the heap was full, more than four rows passed the check's place for
    each that reached the heap.
  - What it remembers is bounded: the verdicts of 65,536 values with at most
    8 MiB of key texts, and over an out-of-core dictionary up to 917,504
    dropped values (5 MiB).
- Sort keys holding XSD casts (`ORDER BY xsd:integer(?v) LIMIT …`) are
  computed for the first key only until a row needs the others, as the keys
  without casts already were.
- FILTER conjuncts pushed into a BGP are compiled after their first eight
  evaluations. A comparison of a variable with a constant keeps the constant's
  value and reads the variable's from its dictionary string without building a
  term. An equality that only terms known beforehand can satisfy (`= "x"`,
  `= <iri>`, `sameTerm`, `IN` and `||` over such, with a string, an IRI, a
  tagged literal or one of an unknown datatype) compares ids and reads no
  string at all.
- Limit of the id form: it finds a constant by its dictionary key. A literal
  that an embedding program interned through `Dictionary::intern_literal` in a
  spelling other than `Term::dict_key`'s has another id than the constant, so
  such a filter does not match it. The loaders, SPARQL Update and the API that
  takes terms all write the canonical key.
- Every value the engine decodes from an id (sort keys, aggregates, `BIND`) is
  read from the slices of its dictionary key (`Value::from_dict_key`), which
  gives the value of the key's term for every literal form.
- The SPARQL JSON writer (`sparql_results::write_select` and with it the
  server) builds rows in one buffer that is passed on every 8 KiB, before a
  longer row and before the closing brackets, instead of several strings per
  cell and one write per row. The output is byte for byte the same, and the byte budget of a response
  refuses the same results.
- API: `EvalStats` has two new public fields, `bound_checked` and
  `bound_dropped`. A program that builds the struct field by field without
  `..Default::default()` has to name them.
- New tests: `tests/dt_topk_bound_layouts.rs` (the same rows on every layout,
  committed, inside a transaction and after a rollback); in `tests/dt_topk.rs`
  a randomized equivalence with full evaluation (`TOPK_SCALE` and `TOPK_SEED`
  run more of it) and work counters for each place the bound reaches; in
  `tests/dt_filter_plan.rs` compiled against evaluated checks over every
  literal form; in `tests/dt_dict_backends.rs` the strings an equality filter
  and a bounded heap read; unit tests of the key decoder, the size of what a
  bound remembers and the JSON writer.

## GAP_PLAN status line
none

## Docs notes
- `docs/DESIGN.md`, streaming executor: a full top-k heap bounds its own
  pattern (`src/query/key_bound.rs`), with the conditions above.
- `README.md` / `docs/DEPLOY.md`: nothing; there is no new option, key or
  format.

## Measured numbers
Kit database (28 M triples) on a machine shared with other builds (load 4 to 8
on 4 vCPUs). Base is the kit's binary of the code this branch starts from;
both were built by rustc 1.89 with `--features rocksdb`, and one server per
binary was run alternately, base and branch twice. Warm medians in ms, both
runs given; every answer was byte for byte that of the base.

| query | snapshot | on disk, stream | on disk, memory | RocksDB |
|---|---|---|---|---|
| q14 (`ORDER BY DESC(?v) ?t ?m LIMIT 100`) | 140 / 135 → 20 / 24 | 380 / 467 → 32 / 37 | 164 / 159 → 36 / 47 | 623 / 653 → 57 / 53 |
| q08 (two ranges, `BIND`) | 65 / 65 → 39 / 39 | 71 / 73 → 80 / 77 | 87 / 82 → 58 / 82 | 108 / 110 → 128 / 90 |
| q06 | 41 / 37 → 38 / 44 | 112 / 114 → 117 / 109 | 60 / 56 → 56 / 58 | 135 / 149 → 200 / 171 |
| q17 | 57 / 50 → 54 / 50 | 135 / 162 → 143 / 140 | 91 / 95 → 92 / 96 | 166 / 169 → 213 / 161 |
| `primaryTitle` equal to a string no title has | 182 / 173 → 52 / 45 | 922 / 936 → 57 / 53 | 227 / 203 → 53 / 53 | 315 / 306 → 134 / 148 |
| titles above a string constant | 186 / 171 → 128 / 108 | 825 / 951 → 835 / 804 | 215 / 321 → 167 / 170 | 377 / 316 → 258 / 248 |
| JSON result of 60 MB | 738 / 837 → 525 / 585 | 1292 / 1178 → 1235 / 1188 | 785 / 837 → 720 / 683 | 1185 / 1047 → 936 / 884 |
| `numVotes`, `primaryTitle`, `ORDER BY ?v ?t ?m LIMIT 100` | 141 / 142 → 20 / 18 | 397 / 397 → 47 / 48 | 190 / 168 → 40 / 37 | 648 / 596 → 62 / 58 |
| the same, `ORDER BY DESC(?m) LIMIT 10` (rows arrive in improving order: nothing to drop) | 148 / 137 → 156 / 144 | 811 / 795 → 884 / 818 | 174 / 172 → 185 / 181 | 688 / 639 → 607 / 621 |

Instructions of one warm request (callgrind), branch / base:

| query | snapshot | on disk, stream |
|---|---|---|
| q14 | 0.13 | 0.09 |
| q08 | 0.40 | 0.84 |
| q06 | 1.01 | 1.00 |
| q17 | 0.84 | 0.98 |
| titles above a string constant | 0.41 | 0.64 |
| JSON result of 60 MB | 0.45 | 0.68 |
| improving order, nothing to drop | 0.99 | 0.99 |

Shapes added in the review, warm medians in ms on the same kit (load 7 to
13 on the 4 vCPUs, so compare the ratios), base → branch. The tables above are from before
the review's changes, which do not touch what they measure except that keys
that are texts became cheaper.

| query (`LIMIT 10` or `100`) | snapshot | on disk, stream | RocksDB |
|---|---|---|---|
| `startYear` equal to a constant, `ORDER BY ?m` | 16 → 17 | 24 → 24 | 124 → 122 |
| `numVotes` above a constant, `ORDER BY ?m` | 66 → 34 | 70 → 58 | 120 → 107 |
| `primaryTitle`, `ORDER BY ?t` | 183 → 133 | 935 → 386 | |
| `averageRating`, then a FILTER on `runtimeMinutes` that keeps few, `ORDER BY ?m` | 110 → 49 | 356 → 242 | |
| the same, `ORDER BY` a `REPLACE` of `STR(?m)` | 78 → 81 | 358 → 369 | 822 → 714 |
| `numVotes`, then a `CONTAINS` on `primaryTitle` that keeps few, `ORDER BY ?m` | 300 → 37 | 722 → 268 | |
| `primaryTitle`, then a `CONTAINS` on `genre` that keeps few, `ORDER BY ?t` | 153 → 195 | 465 → 577 | 1152 → 525 |
| the same, `ORDER BY DESC(?t)` | 177 → 218 | 493 → 646 | 1514 → 931 |

- The last two are the worst case found: a sort key that is another long text
  in every row, read for all rows although a cheap later step loses most of
  them. It costs one read of the dictionary per row, 1.2 to 1.3 times the
  base's time in all, except on RocksDB, where the next step costs more.
- Before the review's changes the first shape took 2.3 times the base's time
  on the snapshot and 13 times in stream mode (the bound was checked before
  the FILTER), and the `REPLACE` twice on the snapshot.
- q06 and q17 gain little or nothing: their year ranges have few distinct
  values, whose verdicts were remembered before, and the time goes to the
  scans.
- Where the wall clock looked slower, server CPU time per request was compared
  over alternated rounds. RocksDB, 12 rounds: q17 median 1.00 of the base
  (slower in 9 of the rounds, so perhaps by a few percent, with 2.5 % fewer
  instructions), q06 0.97. Stream, 6 rounds: q08 1.01. Snapshot, 6 rounds: the
  improving-order query 1.01.
- The first form of the pause (windows of 8,192 checks, an eighth to drop)
  made the improving-order query about 1.3 times as slow on the snapshot; the
  one here does not.
- All 38 kit queries were answered correctly on the snapshot and in stream
  mode. The complete matrix is left to the integration.

## Requests/Not yet
- The literal equality and range filters still visit every triple of their
  predicate. `Evaluator::equal_ids` (`src/query/filter_push.rs`) gives the ids
  an equality conjunct can hold for, for a rule that starts from them.
- The check does not know what the steps below it will cost, so a text key is
  also read for rows a cheap later step would have lost (last two shapes of
  the review's table).
- XML, CSV and TSV results still build a term per cell; only JSON was a cost
  in the measured queries.
- A row the bound admits has its first key computed again by the heap. Handing
  the key on would save that, but needs a second value beside every row of the
  streaming executor; not tried.
- No bound for a first key that depends on two variables, nor for heaps over
  `GROUP BY` rows.
