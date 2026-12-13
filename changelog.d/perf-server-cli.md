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
  RocksDB databases are opened as before. `gbuild` is unchanged: it applies
  a disk query mode only when `GSTORE_DISK_QUERY_MODE` sets one. In either
  mode the VS-tree is marked stale only when the default graph changes
  (the only graph it indexes); after a Stream-mode `gadd` / `gsub` that
  changed it, the next Materialize-mode open rebuilds it (a Stream-mode
  open only with `vstree_on_open`), exactly as after a Materialize-mode
  run — except that a Stream-mode run no longer rebuilds a tree that was
  *already* stale as a side effect of its open. Both modes leave the same
  statements; a term new to the store may get another id in Stream mode
  than in Materialize mode when one batch mixes default-graph triples and
  named-graph quads (by design; no query result depends on ids).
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
  (fails on the base binaries).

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
  does.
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
