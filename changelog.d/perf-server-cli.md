# perf-server-cli — keep-alive under connection churn; gadd / gsub in Stream mode

## Changelog
- **Keep-alive is given up only to a saturated worker pool** (behaviour
  change, HTTP servers: `gserver`, the single-database `Server`, `/api`):
  a kept-alive connection used to give its worker up — its response said
  `Connection: close`, or its idle wait closed it after a last look —
  whenever *any* accepted connection was waiting for a worker. Every
  accepted connection waits a moment, even while idle workers are about to
  take it, so under connection churn (clients reconnecting at the
  keep-alive request limit, short-lived clients beside a connection pool)
  kept-alive connections were closed far too often, each close made a
  client reconnect, which closed more, and clients saw `BrokenPipe` /
  connection resets on requests they had already sent. Now a connection
  yields only while the pool is **saturated**: more connections wait for a
  worker than workers are idle to take them. The intent of review http#15
  is kept (a kept-alive connection does not hold a worker while another
  connection waits for one in vain), and a next request already received
  is still served first. Exact conditions: a response promises keep-alive
  unless the client asked for `Connection: close` / HTTP/1.0 semantics,
  the request limit is reached, keep-alive is off, a shutdown began, or —
  with no further request already buffered — `waiting > idle` at that
  moment; an idle kept-alive connection closes early only when it finds
  `waiting > idle` and its last short look finds nothing on its way.
- The worker pool counts its occupancy in one atomic word (connections
  waiting in the high 32 bits, idle workers in the low 32 bits; one atomic
  update per event, so a reader sees a consistent pair). Workers are
  counted on every path: idle from the moment the pool starts them, taken
  with a connection, idle again after it — normally, after an error or a
  failed TLS handshake, and after a handler panic — and gone when they
  exit, also by unwinding.
- **`gadd` and `gsub` open an on-disk database in Stream mode by default**
  (behaviour change): the open loads neither the dictionary nor the
  default graph into memory and does not rebuild a stale `vstree.kv`, and
  the change is written to the store by id. `GSTORE_DISK_QUERY_MODE=memory`
  selects Materialize mode (the previous behaviour); a value that is not
  understood is logged and ignored, leaving Stream mode. Snapshot and
  RocksDB databases are opened as before. `gbuild` and `gquery` are
  unchanged (`gbuild --disk` reopens nothing; `--incremental` and `gquery`
  open in the built-in Materialize mode unless `GSTORE_DISK_QUERY_MODE`
  names one). In either mode the VS-tree is marked stale only when the
  default graph changes (the only graph it indexes); after a Stream-mode
  `gadd` / `gsub` that changed it, the next Materialize-mode open
  rebuilds it (a Stream-mode open only with `vstree_on_open`), exactly as
  after a Materialize-mode run — except that a Stream-mode run no longer rebuilds a tree that was
  *already* stale as a side effect of its open. Both modes leave the same
  statements; a term new to the store may get another id in Stream mode
  than in Materialize mode when one batch mixes default-graph triples and
  named-graph quads (by design). No query's answers depend on ids, but
  **solution order** does: after such a mixed-batch `gadd`, a query
  without `ORDER BY` over the affected terms may list its solutions in
  another order than after the same `gadd` in Materialize mode (so
  `LIMIT` / `OFFSET` over it may select another, equally valid slice).
  Batches of default-graph triples only, or of quads only, number terms
  identically in both modes (checked: same order of an unordered query
  after a Stream- and a Materialize-mode `gadd` of each kind; a mixed batch
  gave another order).
- **A statement the on-disk store cannot hold now stops `gadd` at that
  statement** (a consequence of the Stream default; behaviour change on
  the failure path): a term longer than the disk layout's B+ tree key
  limit (2038 bytes) fails the run with exit status 1 and `inserted N
  triple(s), then failed: … exceeds the 2038-byte key limit`, keeping and
  saving the N statements before it, as `gadd` documents for failures. In
  Materialize mode (the earlier default, still selected by
  `GSTORE_DISK_QUERY_MODE=memory`) the in-memory insert went on past it,
  the failed write-through stopped the run's writes and `gadd` reported
  `inserted M triple(s) but saving failed`, with only an unspecified part
  of the statements before it on disk (measured: 38 787 of the 50 000
  statements before an over-long literal). `gsub` is unaffected (an
  over-long term is simply absent).
- New library function `gstore::db::default_open_options_preferring(mode)`:
  the process's default open options with `mode` in place of the built-in
  `DEFAULT_DISK_QUERY_MODE` only (installed options and the environment
  still win); `default_open_options()` is it with the built-in mode.
- Documented: the idle wait's 1 ms look is a socket read timeout
  (`SO_RCVTIMEO`), which the kernel rounds up to its timer ticks (about
  8 ms median measured on Linux); it stays a read rather than a `poll(2)`
  because a TLS layer may hold an already decrypted request.
- Tests: `src/server.rs` `keep_alive_tests` — the gauge's arithmetic and
  saturation rule; the pool's accounting on every path (a handler panic, a
  connection dropped unserved by a shutdown, the workers' exit; fails if a
  panic leaves the worker uncounted); responses and idle waits under
  saturated and unsaturated gauges (fail under the old rule; the idle wait
  now reports why it ended, so a yield is told from a timeout without
  timing); `keep_alive_survives_connection_churn_while_workers_are_idle`
  (fails under the old rule); `tls_a_failed_handshake_gives_its_worker_back`
  (feature `tls`). `tests/gadd_gsub_stream_mode.rs` — a randomized
  equivalence applying the same random batches (default-graph triples and
  quads mixed, duplicates, absent statements, freed and reused ids)
  through an in-memory database and on-disk databases in Stream and
  Materialize mode, comparing counts, reports and statements every batch
  and queries after reopening each on-disk one in the other mode; a
  binary-level test showing through the VS-tree's staleness that `gadd` /
  `gsub` open in Stream mode by default and in Materialize mode on request
  (fails on the base binaries). Added in review: the randomized
  equivalence draws objects a dictionary may encode or normalize
  specially (escapes and non-ASCII text, an empty literal, literals and
  IRIs near the key limit, a mixed-case language tag, a non-canonical
  integer, an explicit `xsd:string`);
  `a_strict_run_keeps_the_same_prefix_in_stream_and_materialize_mode`
  (`--strict` `gadd` / `gsub` stopping at a statement that does not
  parse: same exit status, counts and statements in both modes);
  `a_term_too_long_for_the_store_stops_gadd_at_its_statement` (fails on
  the base binaries).

## GAP_PLAN status line
none

## Docs notes
- README.md, "HTTP behaviour and secure defaults", bullet **Keep-alive
  under load**: replace "While connections wait for a worker, a response
  says `Connection: close` …" by: while the worker pool is saturated —
  more connections wait for a worker than workers are idle to take them —
  a response says `Connection: close` and the connection closes after it,
  and an idle kept-alive connection yields its worker after a short look
  for a request already on its way (a 1 ms socket read timeout, which
  Linux rounds up to a few ms). A connection waiting while idle workers
  are about to take it closes nothing.
- docs/DEPLOY.md, "Configuration and logs" (the paragraph on the tools
  without a `conf.ini`) and the `[system]` / storage paragraph that lists
  `gquery`, `gadd`, `gsub`: `gadd` and `gsub` open an on-disk database in
  Stream mode unless `GSTORE_DISK_QUERY_MODE` names a mode
  (`GSTORE_DISK_QUERY_MODE=memory` for Materialize, the earlier default);
  `gquery` and the other tools keep the built-in default. A Stream-mode
  `gadd` / `gsub` does not rebuild a stale `vstree.kv`; the next
  Materialize-mode open (or a Stream-mode open with `vstree_on_open`)
  does. A `gadd` stopped by a statement the store cannot hold (a term
  over the 2038-byte key limit) keeps and saves what came before it.
- docs/DEPLOY.md, worker pool (`thread_num`, `queue_size`): kept-alive
  connections hold their workers until the pool is saturated; size
  `thread_num` above the expected number of concurrently kept-alive
  clients (connection pools) so they keep their connections.
- CHANGELOG.md: the two behaviour changes above go into the "Query
  performance (IMDb benchmark follow-up)" section's behaviour changes.

## Measured numbers
Kit at /home/user/imdb-bench (READY 2026-12-13 14:35 UTC), release builds,
same session, 2026-12-13 14:35–16:16 UTC, 4 vCPUs shared with other
agents' builds and benchmarks (load 1–11). Binaries: **base** =
`bin-baseline` (f585d65, rustc 1.89.0, features rocksdb); **base-1.99** =
f585d65 built with rustc 1.99.1 (default features); **branch** = this
package (50bc8d1, rustc 1.99.1, default features).

Keep-alive under churn — `python3 -I /home/user/imdb-tools/ka_sweep.py BIN
stream` (on-disk layout, Stream mode, `thread_num` 30; each kept-alive
client sends 500 light point queries in bursts of 20 with idle pauses of
100 ms mean, as a connection pool does, beside 2 churn clients opening a
`Connection: close` connection per request),
two passes in the orders base, branch, base-1.99 and base-1.99, branch,
base. Forced closes = responses that said `Connection: close` before the
server's keep-alive request limit; errors are all `BrokenPipe` on reused
connections (one `ConnectionReset` in base pass 1 at 8 clients):

| clients | base forced closes (pass 1 / 2) | base errors | base-1.99 forced closes | base-1.99 errors | branch forced closes | branch errors |
|---|---|---|---|---|---|---|
| 1 | 34.1 % / 42.5 % | 7 / 6 | 46.0 % / 26.0 % | 4 / 4 | 0 / 0 | 0 / 0 |
| 2 | 46.2 % / 36.0 % | 8 / 6 | 43.0 % / 29.1 % | 11 / 7 | 0 / 0 | 0 / 0 |
| 4 | 45.8 % / 46.5 % | 16 / 23 | 44.6 % / 26.8 % | 15 / 24 | 0 / 0 | 0 / 0 |
| 8 | 43.9 % / 45.7 % | 41 / 37 | 41.7 % / 41.5 % | 36 / 52 | 0 / 0 | 0 / 0 |
| 16 | 50.6 % / 46.2 % | 68 / 64 | 52.7 % / 44.5 % | 59 / 58 | 0 / 0 | 0 / 0 |

Requests per second (pass 1 / 2), 1, 2, 4, 8, 16 clients: base
174/173, 344/345, 636/639, 1135/1124, 2050/2038; base-1.99 176/172,
347/346, 646/632, 1134/1111, 2068/1997; branch 180/179, 357/357,
663/640, 1161/1169, 2140/2124 (+1–5 %, the reconnects saved). Branch p99
1.3–4.4 ms (base 3.2–4.9 ms, base-1.99 3.2–7.3 ms). The branch's only
closes are at the server's keep-alive request limit (100 requests per
connection: 5, 10, 20, 40, 80). The churn clients saw no error with any
binary. The kit's baseline file `baseline-ka-sweep-stream.txt` (37 %
forced closes, 27 `BrokenPipe` at 8 clients) is in the same range as
base here.

`gadd` / `gsub` — `BENCH_BIN=BIN BENCH_RESULTS=DIR python3 -I
/home/user/imdb-tools/bench.py update LAYOUT` (a copy of the 3049 MiB
on-disk database, `gadd` then `gsub` of the kit's generated
100000-triple batch; check OK in every run: all added, all removed, total
back to the start):

| binary, layout (mode) | gadd wall s | gadd peak RSS MiB | gsub wall s | gsub peak RSS MiB |
|---|---|---|---|---|
| base, disk-default (Materialize) | 23.6 | 2096 | 31.8 | 2254 |
| base-1.99, disk-default (Materialize) | 23.4 | 2092 | 32.8 | 2249 |
| **branch, disk-default (now Stream)** | **16.3** | **59** | **19.5** | **54** |
| branch, `materialize` (`GSTORE_DISK_QUERY_MODE=memory`) | 22.4 | 2092 | 30.5 | 2249 |
| base, `stream` (`GSTORE_DISK_QUERY_MODE=stream`) | 19.7 | 63 | 25.7 | 58 |
| base-1.99, `stream` | 16.4 | 59 | 19.3 | 54 |

So by default `gadd` peaks at 59 MiB instead of 2.0 GiB (−97 %) and
`gsub` at 54 MiB instead of 2.2 GiB, with 30 % / 40 % less wall time than
base-1.99's default; the branch's default is exactly base-1.99's Stream
mode, and the branch with `GSTORE_DISK_QUERY_MODE=memory` is base's
earlier default (the rest of the base-vs-branch speed difference is the
compiler). The database is 3067.8 MiB after `gsub` in Stream mode,
3071.0 MiB after a Materialize-mode `gsub`.

Correctness — `python3 -I /home/user/imdb-tools/devcheck.py BIN --all`
(snapshot database, warm 3): branch 38 OK, 0 MISMATCH, 0 ERROR (server
VmHWM 8669 MiB); base 38 OK (VmHWM 8717 MiB). A third `--all` run of
base-1.99 lost its server to the machine's out-of-memory killer at x10
(other agents' jobs; load 11, 11 GiB available) and was not repeated.
No query code changed: the sum of the warm medians was base 63.3 s,
branch 59.3 s, and the six queries that differed most (q06 q08 q11 q12
x06 x12, branch 16–21 % faster than base) were rerun alternately on
base-1.99 and the branch: base-1.99 618/1080/9402/476/418/390 ms then
540/1014/8378/438/442/388 ms, branch 512/908/8416/454/390/351 ms then
564/951/8284/535/400/409 ms — the same within this machine's noise, so
the difference to base is the compiler and the load, not this package.

### Review re-measurement (independent reviewer, same session)
2026-12-13 19:25–22:45 UTC, the same kit and machine (load 1–13 from
other agents' jobs, given per run below). Binaries: **base** =
`bin-baseline` (f585d65, rustc 1.89.0, features rocksdb); **base-1.99** =
f585d65 built with rustc 1.99.1 (`cargo +1.99.1 build --release --locked
-p gstore --bins`, default features); **branch** = b72ac73 (this package
plus the review's test and doc commit, which changes no non-test code
but `gadd`'s docs), built the same way.

`python3 -I /home/user/imdb-tools/ka_sweep.py BIN` (defaults: `stream`
layout, `thread_num` 30, 500 requests per kept-alive client in bursts of
20 with exp:100 ms pauses, 2 churn clients), two passes in the orders
base, base-1.99, branch and branch, base-1.99, base (load 8–13):

| clients | base forced closes (pass 1 / 2) | base errors | base-1.99 forced closes | base-1.99 errors | branch forced closes | branch errors |
|---|---|---|---|---|---|---|
| 1 | 26.8 % / 38.5 % | 4 / 6 | 26.9 % / 37.7 % | 9 / 1 | 0 / 0 | 0 / 0 |
| 2 | 27.1 % / 40.0 % | 16 / 13 | 44.0 % / 41.5 % | 8 / 7 | 0 / 0 | 0 / 0 |
| 4 | 27.5 % / 49.7 % | 10 / 22 | 38.4 % / 28.8 % | 17 / 26 | 0 / 0 | 0 / 0 |
| 8 | 33.6 % / 44.7 % | 49 / 45 | 37.8 % / 47.5 % | 45 / 41 | 0 / 0 | 0 / 0 |
| 16 | 41.2 % / 47.7 % | 67 / 78 | 41.0 % / 44.5 % | 48 / 82 | 0 / 0 | 0 / 0 |

Errors are `BrokenPipe` on reused connections (base pass 2 also one
`ConnectionReset`). Requests per second (pass 1 / 2) for 1, 2, 4, 8, 16
clients: base 174.5/173.9, 346.1/353.2, 641.8/649.9, 1091.9/1146.7,
2013.0/2106.4; branch 176.6/177.5, 357.3/360.7, 647.9/654.9,
1166.0/1162.3, 2126.2/2164.4. The branch's only closes are the
100-request keep-alive limit (5, 10, 20, 40, 80); branch p99 4.06–4.68
ms against base's 3.09–7.79 ms under the same load. The churn clients
saw no error with any binary. This confirms the implementer's table.

A **saturated** pool, which the default sweep never reaches: the same
sweep with `--server-threads 8 --clients 4,8,16,24` (8 workers for up to
24 kept-alive clients plus 2 churn clients; load 1–3):

| clients | base forced closes / errors | base-1.99 | branch |
|---|---|---|---|
| 4 | 34.3 % / 23 | 33.1 % / 17 | 0 % / 0 |
| 8 | 33.0 % / 36 | 32.8 % / 42 | 9.5 % / 9 |
| 16 | 43.3 % / 73 | 41.3 % / 83 | 34.6 % / 68 |
| 24 | 54.0 % / 97 | 51.4 % / 132 | 51.3 % / 107 |

Once kept-alive clients and churn exceed the workers, the pool really is
saturated and kept-alive connections yield as review http#15 requires
(a client that sends on a connection the server has just closed sees
`BrokenPipe`); the branch then closes no more than base (its rule yields
only where base's does: `waiting > idle` implies `waiting > 0`), and fewer
while the pool is only sometimes saturated (8 clients). Throughput was
the same (base 3242.9, branch 3230.1 req/s at 24 clients).

`BENCH_BIN=BIN BENCH_RESULTS=DIR python3 -I
/home/user/imdb-tools/bench.py update LAYOUT` (the kit's 100 000-triple
batch on a copy of the 3049 MiB on-disk database; check OK in every run;
load 1–3):

| binary, layout (mode) | gadd wall s / user s / peak RSS MiB | gsub wall s / user s / peak RSS MiB |
|---|---|---|
| base, disk-default (Materialize) | 22.2 / 19.7 / 2096 | 29.9 / 26.6 / 2253 |
| base-1.99, disk-default (Materialize) | 21.8 / 19.6 / 2092 | 29.6 / 26.4 / 2249 |
| **branch, disk-default (now Stream)** | **16.7 / 15.5 / 59** | **18.7 / 18.4 / 53** |
| branch, `materialize` | 22.8 / 19.8 / 2092 | 31.1 / 27.3 / 2249 |

This confirms the implementer's table (gadd −23 % wall time and −97 %
peak memory against base-1.99's default, gsub −37 % and −98 %). A larger
batch, looking for a size where Stream mode loses (`--batch 400000`,
branch, load 5–7): `disk-default` (Stream) gadd 71.8 s / 91 MiB, gsub
86.4 s / 62 MiB; `materialize` gadd 77.8 s / 2092 MiB, gsub 89.8 s / 2288
MiB, check OK. Past the Materialize open both modes cost the same per
added statement (about 184 µs between 100 000 and 400 000 here), so
Stream mode keeps its lead of about the open time (−8 % at 400 000) and
its memory: a larger batch did not make the new default slower.

`python3 -I /home/user/imdb-tools/devcheck.py BIN --all` (snapshot
database, warm 3): branch 38 OK, 0 MISMATCH, 0 ERROR (VmHWM 8669 MiB,
load 3); base 38 OK (VmHWM 8682 MiB, load 9). Sum of warm medians: base
60.9 s, branch 57.7 s; the largest differences (q06 −18 %, q10 −21 %, q14
−13 %, x12 −13 %, branch faster) are in queries whose code this package
does not touch. The sub-millisecond controls (q01 q03 q15 q19) read
0.11–0.18 ms on base and 0.16–0.31 ms on the branch in these two runs;
rerun back to back with `devcheck.py BIN q01 q03 q15 q19 q20 x04 --warm
40` (load 3–6) they were the same: q01 / q03 / q15 / q19 / q20 / x04
warm medians branch 0.111 / 0.133 / 0.093 / 0.121 / 0.312 / 0.173 ms,
base-1.99 0.127 / 0.134 / 0.117 / 0.137 / 0.329 / 0.166 ms, base 0.112 /
0.130 / 0.135 / 0.118 / 0.307 / 0.152 ms. The `--all` gap was the
machine (the two runs saw different loads), not the gauge, which adds
one atomic load per response and per idle-wait tick and three atomic
updates per connection.

## Requests/Not yet
- Pre-existing, not changed (found while testing the TLS path): a
  plain-HTTP request sent to the TLS port holds its worker until the
  server's `read_timeout` (default 30 s) passes. The server answers the
  failed handshake with a TLS alert, then writing the `400` through
  `rustls` waits for the unfinished handshake to read more (measured: the
  connection closed 3.03 s after the request with `read_timeout = 3 s`).
  It is within the existing slow-client bound (a client may hold a worker
  for `read_timeout` anyway); a fix would mark the connection's socket
  reads as failed while the error response is written (as a passed head
  deadline already does). Left for the integrator / a later round.
- Known property under saturation (unchanged from the base design, but
  now reached only when the pool really is saturated): several idle
  kept-alive connections may notice the same saturation within one
  look and all yield, so a single waiting connection can close more than
  one kept-alive connection. Counting a yielding connection as
  "about to be idle" would avoid it; not needed while `thread_num`
  exceeds the kept-alive clients.
- Found in review, not this package's (both modes, unchanged): a large
  `gadd` costs more per statement than a small one. On a synthetic
  2-million-triple disk database (release branch binaries, kit lock held,
  load ~1) `gadd` of 50 000 / 200 000 new triples took 3.9 / 24.2 s user
  in Stream mode and 5.6 / 27.7 s in Materialize mode (4× the statements,
  6× / 5× the time; Stream mode's peak RSS grew from 48 to 167 MiB; not
  profiled); `gsub` scaled linearly (7.4 / 29.9 s Stream, 7.4 / 29.6 s Materialize). Stream
  mode was not slower than Materialize at either size, so the new default
  has no crossover there; the superlinear store cost is a later target.
