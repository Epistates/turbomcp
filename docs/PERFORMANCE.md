# Performance

These are measurements of TurboMCP 4.0.0-beta.4 on one machine, with the
commands that produced them, so anyone can rerun them. They cover a single
dispatch, a tool call's round trip, throughput and tail latency under
concurrency, and a four-hour soak run on beta.1. Where the official Rust SDK
(`rmcp`) was measured too, both numbers are here, including the cases where
rmcp is faster.

Nothing here is a general claim. The numbers hold for this machine, this
toolchain, a one-tool server and small messages. Compare results only within one
run on one machine.

## December 11 validation run

The [18 load measurements](measurements/2026-12-11-load.csv) compare the two
pipe implementations and measure TurboMCP HTTP alone on macOS arm64. Each
cell used a one-second warmup and ten seconds of calls with response checks.
The separate release parity gate passed for both revisions against rmcp 3.13.
This machine was also compiling feature combinations. Treat the measurements
as diagnostics. In particular, at 64 callers on the 2026 pipe, TurboMCP p99
was 12,060 µs and rmcp p99 was 4,203 µs.

A [repeat without concurrent builds](measurements/2026-12-11-pipe64.csv)
did not reproduce that large gap. At 64 callers the 2026 pipe measured
144,651 calls/s and 650 µs p99 for TurboMCP versus 133,846 calls/s and
638 µs for rmcp. The 2025 pipe measured 167,361 calls/s and 637 µs versus
154,487 calls/s and 554 µs. Both comparisons favor TurboMCP for throughput
and rmcp for p99 in this run. Reproduce from `crates/turbomcp-interop` with
`TURBOMCP_LOAD_CONCURRENCY=64 TURBOMCP_LOAD_TRANSPORTS=pipe cargo test --release --locked --test load -- --ignored --nocapture`.

The [120-second mixed HTTP run](measurements/2026-12-11-soak.csv) recorded
9,610,599 steady calls, 2,402 sessions, 2,400 cancellations, 596 listens and
zero errors. Peak sampled RSS was 40,576 KiB. After drain, RSS was 38,512 KiB
and 11 descriptors were open. Reproduce with
`TURBOMCP_SOAK_SAMPLE_SECS=5 just soak 120`. For release qualification, use
the manual Release soak workflow or `just soak 14400` on the candidate.
The longer historical measurements below use their original dependencies.

## Machine and revision

| | |
|---|---|
| Revision | `cbef50b3` plus the audit fixes in this change set (4.0.0-beta.4) |
| Date | 2026-12-10 |
| CPU | Apple M4 Max, 16 cores |
| Memory | 128 GB |
| OS | macOS (Darwin 27.2.0, arm64) |
| Toolchain | rustc 1.100.1, release profile |
| rmcp | 3.11.0 at measurement time. The interop suite now uses 3.13.0. |
| tokio | 1.54.1 |

The sweep shared the machine with other work. Each SDK drives both ends of the
connection, its own client against its own server, with the same one-tool
server: `add(a, b)` on two integers, returning text. The codec is `serde_json`
(the `simd` feature is off). The load test ran twice; the tables below are the
second, less contended run: the first is in `target/perf/20261210-221041/`
and the second in `target/perf/20261210-221041-run2/`. Later sections record
the fixes made during beta development; their before/after tables stay at the
revisions that measured them.

## How to reproduce

```sh
just perf-sweep   # under 10 minutes here; results in target/perf/<time>/
just soak         # four hours; one CSV row every 10 s in target/soak/
```

`just perf-sweep` records the machine and revision in `machine.txt`, then runs:

- `cargo bench -p turbomcp --bench dispatch` (Criterion);
- `cargo bench --bench sdk_comparison` in `crates/turbomcp-interop` (Criterion);
- the load test, `cargo test --release --test load -- --ignored` in
  `crates/turbomcp-interop`.

Criterion runs with its default warm-up and sample settings. The intervals below
are its 95% confidence intervals.

## One dispatch

The server alone, with no transport: a `tools/call` request handed to the
dispatcher and its response produced (`crates/turbomcp/benches/dispatch.rs`).

| Benchmark | Time |
|---|---|
| `tools/call` | 3.76 µs (3.74-3.79) |
| `tools/call`, authenticated caller | 3.65 µs (3.64-3.67) |
| `tools/call`, wide input schema | 4.12 µs (4.10-4.13) |
| wide call, `Composite` mount | 4.61 µs (4.60-4.62) |
| wide call, generic server | 4.12 µs (4.10-4.14) |
| wide call, HTTP headers observed | 4.59 µs (4.58-4.61) |
| `tools/call`, `2025-11-25` session | 2.97 µs (2.96-2.98) |
| encode one response | 191 ns (190-193) |
| decode one request | 629 ns (628-630) |

The three `tools/call` cases above and the two codec cases are also counted
in instructions, under Valgrind
(`crates/turbomcp/benches/dispatch_instructions.rs`, run with
`just bench-instructions`, Linux only). Each dispatch case is a run of 16
identical calls, which averages out the run-to-run variation that randomly
seeded hash maps cause (under 2% between runs). Instruction counts don't move
with the machine's load, so CI uses them as the regression gate: it measures
each change's base revision first, and fails the change when any case costs
more than 5% more instructions. See the [per-case instruction report](INSTRUCTION_REPORT.md) for comparison commands.

## One tool call, round trip

One caller, one call at a time, after the handshake: the client sends
`tools/call`, the server answers, and the client has the result
(`crates/turbomcp-interop/benches/sdk_comparison.rs`). The pipe is an in-process
`tokio::io::duplex` with newline-delimited JSON, the same framing as stdio.
HTTP is Streamable HTTP over loopback.

| Transport | Revision | TurboMCP | rmcp |
|---|---|---|---|
| pipe | `2025-11-25` | 20.64 µs (20.50-20.80) | 25.36 µs (25.25-25.49) |
| pipe | `2026-07-28` | 24.28 µs (24.05-24.54) | 27.65 µs (27.36-27.99) |
| HTTP | `2025-11-25` | 69.45 µs (68.90-70.17) | not measured |
| HTTP | `2026-07-28` | 71.69 µs (71.12-72.37) | not measured |

On the pipe, a TurboMCP call takes about 19% less time than an rmcp call on
`2025-11-25` and 12% less on `2026-07-28`.

Over HTTP, a `2025-11-25` call is stateful (it carries a session) and cost about
twice a stateless `2026-07-28` call in beta.1. That's fixed since: the two are
now within 4% of each other. See
[stateful HTTP after the fix](#stateful-http-after-the-fix).

## Throughput under concurrency

`C` tasks share one client and call `add` in a loop for 10 seconds, after a
one-second warm-up (`crates/turbomcp-interop/tests/load.rs`). Each cell reports
calls per second and the p50 and p99 latency of a single call. Both SDKs run in
one process, one cell at a time.

### Pipe

| Revision | C | TurboMCP calls/s | p50 / p99 | rmcp calls/s | p50 / p99 |
|---|---|---|---|---|---|
| `2025-11-25` | 1 | 86,813 | 11 / 17 µs | 56,587 | 17 / 28 µs |
| `2025-11-25` | 16 | 157,078 | 99 / 194 µs | 164,852 | 95 / 150 µs |
| `2025-11-25` | 64 | 172,729 | 375 / 627 µs | 168,078 | 375 / 505 µs |
| `2026-07-28` | 1 | 62,020 | 16 / 20 µs | 51,903 | 18 / 28 µs |
| `2026-07-28` | 16 | 136,467 | 115 / 208 µs | 142,146 | 111 / 166 µs |
| `2026-07-28` | 64 | 151,410 | 423 / 626 µs | 144,162 | 440 / 565 µs |

Where each SDK leads:

- On `2025-11-25`, TurboMCP has 53% more calls per second with one caller, 5%
  fewer at 16 and 3% more at 64. rmcp has the lower p99 at 16 and 64 callers.
- On `2026-07-28`, TurboMCP has 19% more calls per second with one caller, 4%
  fewer at 16 and 5% more at 64, with the lower p50 at 64. rmcp keeps the lower
  p99 at 16 and 64. TurboMCP's throughput now rises 11% between 16 and 64
  callers; in beta.1 it fell 8%.

### Streamable HTTP, TurboMCP only

| Revision | C | Calls/s | p50 / p99 |
|---|---|---|---|
| `2025-11-25` | 1 | 16,826 | 58 / 91 µs |
| `2025-11-25` | 16 | 102,114 | 152 / 249 µs |
| `2025-11-25` | 64 | 119,841 | 526 / 853 µs |
| `2026-07-28` | 1 | 15,918 | 61 / 93 µs |
| `2026-07-28` | 16 | 98,888 | 157 / 256 µs |
| `2026-07-28` | 64 | 116,713 | 540 / 872 µs |

In beta.1, stateful `2025-11-25` throughput stopped near 10,800 calls a second
however many callers there were, and its latency grew with the queue (fixed
since; see [stateful HTTP after the fix](#stateful-http-after-the-fix)).
Stateless `2026-07-28` scaled to about 71,500 calls a second at 16 callers, then
dropped at 64 (also fixed since; see
[HTTP under concurrency](#http-under-concurrency)). Both revisions now keep
scaling to 64 callers, at about 117-120k calls a second.

### Why rmcp has no HTTP numbers

rmcp 3.11's Streamable HTTP client opened a new TCP connection for every call in
this loop, rather than reusing one. Each closed connection waits in `TIME_WAIT`
for 30 seconds on macOS, so at several thousand calls a second the run used up
the operating system's 16,384 local ports in under three seconds and every
later call failed. That happened with rmcp's default server settings and with
JSON responses and no sessions. A number from that run would measure the OS's
port range, so the table leaves rmcp out.

To include it anyway, set `TURBOMCP_LOAD_RMCP_HTTP=1`. The rmcp server setup is
`rmcp_http` in `crates/turbomcp-interop/fixtures/adders.rs`.

## Soak (historical, 2026-11-20)

One Streamable HTTP server under mixed traffic for four hours
(`crates/turbomcp/tests/soak.rs`), on beta.1 (`57b6b8f1`), from 00:05 to 04:05
ET on 2026-11-20. It has not been rerun for 4.0.0-beta.4. All of this ran at
once, for the whole run:

- 16 tasks making stateless `2026-07-28` tool calls as fast as they could;
- 2 tasks churning stateful sessions, 10 a second each: connect, call once,
  then close, which sends the session's `DELETE`;
- 2 tasks calling a slow tool and cancelling the call a few milliseconds
  later, 10 a second each;
- 1 task opening `subscriptions/listen` streams and dropping them.

Every 10 seconds the harness recorded the process's resident memory, its open
file descriptors, and the calls, errors and latency of that window
(`target/soak/<time>.csv`). It fails on any error, and on memory or descriptors
that keep growing after the first quarter of the run.

| | |
|---|---|
| Result | passed |
| Tool calls | 853,335,904 (59,259 a second on average) |
| Stateful sessions opened and closed | 288,002 |
| Calls cancelled | 288,000 |
| Listen streams | 71,642 |
| Errors | 0 |

| Hour | Resident memory (median) | Calls/s | p50 | p99 |
|---|---|---|---|---|
| 1 | 79.1 MiB | 59,635 | 261 µs | 414 µs |
| 2 | 83.4 MiB | 59,061 | 262 µs | 415 µs |
| 3 | 83.4 MiB | 58,717 | 265 µs | 421 µs |
| 4 | 83.5 MiB | 59,625 | 261 µs | 414 µs |

Memory rose from 51 MiB at the first sample to 83.3 MiB by the end of the first
hour, as allocator pools and buffers filled, then stayed between 83.2 and 83.5
MiB for the remaining three hours. Open file descriptors held at 87-88 and fell
to 24 when the load stopped. Throughput and latency didn't drift from the first
hour to the last.

The steady traffic is stateless. Stateful traffic here is the session churn,
one call per session, so the soak doesn't load the stateful path the way the
throughput test does.

## Stateful HTTP after the fix

In beta.1, each call on a session was recorded in the server's event store
(`InMemoryEventStore`, on by default), the record a client resumes a dropped
stream from. Most calls answer with plain JSON, which no client can resume, so
the store filled to its 10,000-stream limit within about a second. From then
on, every new call scanned all 10,000 streams under the store's lock to choose
one to evict. A profile of the beta.1 server under 64 callers (macOS `sample`)
put 73% of the process's busy samples in those scans.

Two changes followed. The store now keeps finished streams in the order they
finished, so eviction is a lookup at the front, not a scan. And a call
answered with plain JSON no longer reaches the store at all: its messages are
recorded only once its response becomes a resumable stream.

The same sweep on the same machine, before (beta.1, `57b6b8f1`) and after
(`8325698c`):

| C | Before calls/s | p50 / p99 | After calls/s | p50 / p99 |
|---|---|---|---|---|
| 1 | 7,173 | 138 / 160 µs | 17,184 | 57 / 73 µs |
| 16 | 10,467 | 1,353 / 4,807 µs | 65,064 | 240 / 418 µs |
| 64 | 10,839 | 5,673 / 10,607 µs | 62,981 | 1,012 / 1,612 µs |

One call's round trip went from 147.67 µs (147.22-148.16) to 64.40 µs
(64.29-64.52). A stateful call now costs about what a stateless one does: in
the same after-sweep, `2026-07-28` measured 69.13 µs and 60,917 calls/s at 64
callers. The first change alone gave 16,585, 64,622 and 61,198 calls/s at 1, 16
and 64 callers; the second adds little throughput on top, and keeps calls that
can't be resumed out of the store.

The rest of the after-sweep matched beta.1 within the noise between runs on
this machine. Benchmarks the change can't reach moved by up to 8% (one dispatch
measured 3.65 µs, against 3.39 µs before), and stateless HTTP at 16 callers,
which neither change touches, measured 71,511, 61,818 and 56,899 calls/s in
three runs. Treat differences of about 10% or less between runs as noise.

## HTTP under concurrency

With the event store fixed, HTTP throughput on both revisions still stopped
rising past 16 callers. A profile of stateless `2026-07-28` HTTP at 64 callers
put most of the process's lock waits in copies of the endpoint's shared state:
axum copies it several times for every request, and each copy and its drop took
a lock (the shutdown token's) that every request shares. The state now sits
behind one reference-counted pointer, so a copy takes no lock.

Before (`8325698c`) and after (`92eaefc3`), run alternately on the same
machine, twice each; the table gives the mean of the two runs.

| Revision | C | Before calls/s | After calls/s |
|---|---|---|---|
| `2025-11-25` | 1 | 17,351 | 17,614 |
| `2025-11-25` | 16 | 65,857 | 74,883 |
| `2025-11-25` | 64 | 63,591 | 77,242 |
| `2026-07-28` | 1 | 15,592 | 15,806 |
| `2026-07-28` | 16 | 60,934 | 70,747 |
| `2026-07-28` | 64 | 61,152 | 72,016 |

Each pair of runs agreed within 3%. The full sweep at `92eaefc3` measured the
same: 72,969 calls/s at 64 callers on `2026-07-28` (p50 869 µs, p99 1,407 µs)
and 77,755 on `2025-11-25` (p50 815 µs, p99 1,314 µs). One caller's round trip
didn't change (68.62 µs on `2026-07-28`), since the lock only cost anything when
requests contended for it.

## Open work

This is the measured gap we're working on before 4.0.0. This page will carry
before and after numbers from the same sweep on the same machine.

- **The pipe at 16 callers**, where rmcp is 4-5% ahead on both revisions, and
  **tail latency at 16 and 64 callers**, where rmcp's p99 is 10-23% lower. The
  old `2026-07-28` gap is otherwise closed: TurboMCP now leads by 5% at 64
  callers and its throughput no longer falls between 16 and 64. A profile of the
  old gap showed a `2026-07-28` call costing about 60% more CPU than a
  `2025-11-25` call, spread over the larger messages each request and response
  carries on that revision and the per-request handling of them. A larger pipe
  buffer didn't change it.
