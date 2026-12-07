# Performance

These are measurements of TurboMCP 4.0.0-beta.1 on one machine, with the
commands that produced them, so anyone can rerun them. They cover a single
dispatch, a tool call's round trip, throughput and tail latency under
concurrency, and a four-hour soak. Where the official Rust SDK (`rmcp`) was
measured too, both numbers are here, including the cases where rmcp is faster.

Nothing here is a general claim. The numbers hold for this machine, this
toolchain, a one-tool server and small messages. Compare results only within one
run on one machine.

## Machine and revision

| | |
|---|---|
| Revision | `57b6b8f1` (4.0.0-beta.1 plus the harnesses) |
| Date | 2026-11-20 |
| CPU | Apple M4 Max, 16 cores |
| Memory | 128 GB |
| OS | macOS (Darwin 27.2.0, arm64) |
| Toolchain | rustc 1.100.0, release profile |
| rmcp | 3.11.0, pinned in `crates/turbomcp-interop/Cargo.lock` |
| tokio | 1.54.1 |

The sweep ran alone in the machine's build queue. Each SDK drives both ends of
the connection, its own client against its own server, with the same one-tool
server: `add(a, b)` on two integers, returning text. The codec is `serde_json`
(the `simd` feature is off).

## How to reproduce

```sh
just perf-sweep   # under 10 minutes here; results in target/perf/<time>/
just soak         # four hours; one CSV row every 10 s in target/soak/
```

`just perf-sweep` records the machine and revision in `machine.txt`, then runs:

- `cargo bench -p turbomcp --bench dispatch` (Criterion);
- `cargo bench --bench sdk_comparison` in `crates/turbomcp-interop` (Criterion);
- the load test, `TURBOMCP_LOAD=1 cargo test --release --test load` in
  `crates/turbomcp-interop`.

Criterion runs with its default warm-up and sample settings. The intervals below
are its 95% confidence intervals.

## One dispatch

The server alone, with no transport: a `tools/call` request handed to the
dispatcher and its response produced (`crates/turbomcp/benches/dispatch.rs`).

| Benchmark | Time |
|---|---|
| `tools/call` | 3.39 µs (3.38-3.40) |
| `tools/call`, authenticated caller | 3.42 µs (3.40-3.44) |
| `tools/call`, wide input schema | 3.89 µs (3.88-3.89) |
| encode one response | 164 ns (164-165) |
| decode one request | 1.16 µs (1.16-1.17) |

The same five cases are also counted in instructions, under Valgrind
(`crates/turbomcp/benches/dispatch_instructions.rs`, run with
`just bench-instructions`, Linux only). Each dispatch case is a run of 16
identical calls, which averages out the run-to-run variation that randomly
seeded hash maps cause (under 2% between runs). Instruction counts don't move
with the machine's load, so CI uses them as the regression gate: it measures
each change's base revision first, and fails the change when any case costs
more than 5% more instructions.

## One tool call, round trip

One caller, one call at a time, after the handshake: the client sends
`tools/call`, the server answers, and the client has the result
(`crates/turbomcp-interop/benches/sdk_comparison.rs`). The pipe is an in-process
`tokio::io::duplex` with newline-delimited JSON, the same framing as stdio.
HTTP is Streamable HTTP over loopback.

| Transport | Revision | TurboMCP | rmcp |
|---|---|---|---|
| pipe | `2025-11-25` | 19.17 µs (19.13-19.21) | 24.14 µs (24.08-24.20) |
| pipe | `2026-07-28` | 25.41 µs (25.34-25.48) | 25.86 µs (25.83-25.90) |
| HTTP | `2025-11-25` | 147.67 µs (147.22-148.16) | not measured |
| HTTP | `2026-07-28` | 68.52 µs (68.42-68.61) | not measured |

On the pipe, a TurboMCP call takes about 21% less time than an rmcp call on
`2025-11-25`. On `2026-07-28` the two are within 2% of each other.

Over HTTP, a `2025-11-25` call is stateful (it carries a session) and cost about
twice a stateless `2026-07-28` call in beta.1. That's fixed since; see
[stateful HTTP after the fix](#stateful-http-after-the-fix).

## Throughput under concurrency

`C` tasks share one client and call `add` in a loop for 10 seconds, after a
one-second warm-up (`crates/turbomcp-interop/tests/load.rs`). Each cell reports
calls per second and the p50 and p99 latency of a single call. Both SDKs run in
one process, one cell at a time.

### Pipe

| Revision | C | TurboMCP calls/s | p50 / p99 | rmcp calls/s | p50 / p99 |
|---|---|---|---|---|---|
| `2025-11-25` | 1 | 77,687 | 12 / 17 µs | 59,754 | 16 / 20 µs |
| `2025-11-25` | 16 | 177,315 | 89 / 168 µs | 171,028 | 92 / 139 µs |
| `2025-11-25` | 64 | 183,957 | 346 / 548 µs | 168,601 | 377 / 468 µs |
| `2026-07-28` | 1 | 52,822 | 18 / 20 µs | 53,764 | 18 / 21 µs |
| `2026-07-28` | 16 | 135,574 | 115 / 207 µs | 147,030 | 107 / 161 µs |
| `2026-07-28` | 64 | 125,148 | 505 / 753 µs | 145,737 | 438 / 516 µs |

Where each SDK leads:

- On `2025-11-25`, TurboMCP has the higher throughput at every level: 30% more
  calls per second with one caller, 4% more at 16 and 9% more at 64. rmcp has
  the lower p99 at 16 and 64 callers.
- On `2026-07-28`, rmcp leads under concurrency: 8% more calls per second at 16
  callers and 16% more at 64, with a lower p99 at both. With one caller the two
  are within 2%. TurboMCP's throughput also drops between 16 and 64 callers,
  where rmcp's holds.

### Streamable HTTP, TurboMCP only

| Revision | C | Calls/s | p50 / p99 |
|---|---|---|---|
| `2025-11-25` | 1 | 7,173 | 138 / 160 µs |
| `2025-11-25` | 16 | 10,467 | 1,353 / 4,807 µs |
| `2025-11-25` | 64 | 10,839 | 5,673 / 10,607 µs |
| `2026-07-28` | 1 | 15,648 | 63 / 78 µs |
| `2026-07-28` | 16 | 71,511 | 213 / 400 µs |
| `2026-07-28` | 64 | 61,197 | 1,041 / 1,662 µs |

In beta.1, stateful `2025-11-25` throughput stops near 10,800 calls a second
however many callers there are, and its latency grows with the queue (fixed
since; see [stateful HTTP after the fix](#stateful-http-after-the-fix)).
Stateless `2026-07-28` scales to about 71,500 calls a second at 16 callers, then
drops at 64 (also fixed since; see
[HTTP under concurrency](#http-under-concurrency)).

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

## Soak

One Streamable HTTP server under mixed traffic for four hours
(`crates/turbomcp/tests/soak.rs`), on the same machine and revision, from 00:05
to 04:05 ET on 2026-11-20. All of this ran at once, for the whole run:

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

- **`2026-07-28` on the pipe under concurrency**, where rmcp is 7-16% faster and
  TurboMCP's throughput falls from 16 callers to 64. A profile shows a
  `2026-07-28` call costing about 60% more CPU than a `2025-11-25` call, spread
  over the larger messages each request and response carries on that revision
  and the per-request handling of them. A larger pipe buffer didn't change it.
