# Two-lane daemon transport on Linux

[Protocol and migration notes](protocol.md) · [Measurements by run](measurements.csv) · [Model and counterexamples](../../crates/cua-driver-live/models/daemon_lanes.md)

This compares `cua-driver` on main at `dafa3ed31d7c11495f613eb145474296e55cfb38`
with the two-lane prototype at `97d03240b31b88e5a5e53c60c83ed4a400abd0a2`.
The benchmark replays 1920 × 1080 JPEGs at the preview publisher and checks
every recovered image. The rates describe the local transport. Camera
capture, compression, model inference and network delivery are outside the
timed interval. A separate X11 test covers real capture and MCP conversion.

**At 60 fps, Stop p99 fell from 2.12 ms to 1.02 ms** on a mixed
image with flat areas, contrasting rows and a textured inset. Both
builds sustained 60 fps on that fixture without interrupts. V1 delivered
58.92 fps during repeated Stops, which can invalidate a pending preview.
The largest v1 control record for a frame was 126 bytes, including its
sequence and routing fields. The descriptor alone was at most 76 bytes.

Stop can interrupt a pending action while the media worker publishes
frames. Scheduling still affects latency. Idle MCP ping was slower, and
the socket-backed MCP tool call had a higher idle p99. The SDK still
produces image strings, so the media worker decodes base64 before the
handoff. A byte-producing camera could eliminate that conversion.

## Results

Each latency cell shows **p50 / p90 / p99 in microseconds**. The
Complete column counts successful attempts out of the original schedule. Each summary
pools the completed runs for that build and workload. The
[CSV](measurements.csv) includes each attempt and the pooled rows
marked `all`.

There were 72 attempts across seven series. The 71 completed runs
included 1,410 measured seconds of concurrent traffic, 11,574 Stop
replies with matching interrupted actions and 52,981 verified frame
copies. One legacy connection reset during the 60 fps noise test.

### Idle control

| Path | Calls per build | Main (µs) | V1 (µs) |
| --- | ---: | ---: | ---: |
| Socket get_config | 8,000 | 548.3 / 632.6 / 1,074.7 | 384.3 / 465.8 / 592.3 |
| MCP get_config | 8,000 | 720.1 / 842.0 / 1,772.4 | 560.4 / 671.4 / 2,201.1 |
| Direct get_config | 8,000 | 4,475.4 / 5,270.0 / 6,750.5 | 362.2 / 440.9 / 544.5 |
| Cold CLI get_config | 400 | 31,022.0 / 39,165.2 / 49,326.1 | 30,433.6 / 35,302.7 / 49,774.9 |
| MCP ping | 8,000 | 114.3 / 166.7 / 328.0 | 257.4 / 341.1 / 1,034.1 |

Across 8,000 uninstrumented `get_config` calls per build, the median
socket round trip fell 30% (548.3 to 384.3 µs). The p99 fell 45% (1,074.7
to 592.3 µs). Both improved in each of the four paired rounds. Both
medians were above the 300 µs reference on this shared guest.

The MCP proxy median also improved, from 720.1 to 560.4 µs. Its p99
**increased** from 1,772.4 to 2,201.1 µs, with higher tails in three of
the four rounds. Main answered an idle MCP ping locally. V1 sends it to
the daemon, increasing its median by 143.1 µs. Starting a fresh CLI
process still took about 30 ms. Its median improved by 0.59 ms and its
p99 rose by 0.45 ms.

### Instrumented cost per control call

| Path | Build | Calls | CPU (µs) | Allocations | KiB requested |
| --- | --- | ---: | ---: | ---: | ---: |
| Direct | main | 4,000 | 4,366.8 | 28,869.4 | 3,426.5 |
| Direct | v1 | 4,000 | 449.5 | 374.4 | 52.6 |
| MCP socket | main | 4,000 | 999.8 | 424.7 | 180.3 |
| MCP socket | v1 | 4,000 | 785.2 | 428.7 | 62.0 |

The biggest change was in direct SDK stdio. Borrowing the inventory
cut requested allocation bytes per call by 98.5% and reduced median
latency from 4.48 ms to 0.36 ms. Main's socket proxy already cached its
inventory. Across that proxy and daemon, requested bytes fell 65.6%,
while the number of allocations rose from 425 to 429 per call. These
measurements cover the complete call path, including framing and dispatch.

### During interrupts

Ping and Stop share the live stream with the preview. The MCP
`get_config` column uses a concurrent stdio proxy on a second connection.
Each build had four 30-second attempts per rate. Both fixtures are
synthetic JPEGs at quality 85. Noise uses seeded pseudorandom pixels.

| Source, fps | Build | Complete | Ping (µs) | Stop (µs) | MCP get_config (µs) | Stops |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| No video | main | 4/4 | 234.0 / 321.6 / 767.8 | 263.8 / 354.8 / 663.3 | 1,025.5 / 1,308.6 / 2,718.8 | 1,188 |
| No video | v1 | 4/4 | 255.6 / 328.7 / 663.1 | 291.9 / 378.3 / 726.8 | 833.3 / 1,000.9 / 2,155.5 | 1,187 |
| Mixed 30 | main | 4/4 | 243.9 / 359.6 / 1,934.7 | 274.6 / 401.5 / 2,238.6 | 1,025.0 / 1,243.9 / 3,212.8 | 1,188 |
| Mixed 30 | v1 | 4/4 | 256.7 / 345.9 / 545.9 | 298.8 / 375.1 / 603.7 | 850.6 / 1,063.7 / 1,624.6 | 1,187 |
| Mixed 60 | main | 4/4 | 239.4 / 828.6 / 2,113.7 | 282.6 / 850.4 / 2,118.1 | 1,013.0 / 1,258.1 / 4,012.9 | 1,186 |
| Mixed 60 | v1 | 4/4 | 241.7 / 328.7 / 621.1 | 288.9 / 376.0 / 1,015.4 | 830.3 / 1,021.7 / 1,939.2 | 1,187 |
| Noise 30 | main | 4/4 | 238.9 / 4,036.3 / 7,411.2 | 275.6 / 3,921.6 / 7,354.5 | 970.9 / 1,218.1 / 2,448.7 | 1,187 |
| Noise 30 | v1 | 4/4 | 242.8 / 333.5 / 418.2 | 291.8 / 374.5 / 540.7 | 823.7 / 1,042.2 / 1,426.0 | 1,187 |
| Noise 60 | main | 3/4 | 262.7 / 5,307.9 / 7,300.9 | 303.5 / 5,397.9 / 7,690.1 | 944.5 / 1,131.0 / 1,450.3 | 891 |
| Noise 60 | v1 | 4/4 | 224.5 / 310.1 / 423.0 | 277.6 / 358.1 / 623.0 | 799.2 / 998.5 / 1,894.2 | 1,186 |

At a 60 fps mixed source, the median Stop was nearly unchanged
(283 to 289 µs). The p99 fell from 2.12 ms to 1.02 ms. V1's no-video
Stop p99 was 0.73 ms. A descriptor keeps a frame out of the command
stream, but it cannot eliminate scheduling delays or make a serial
stream preempt bytes already written.

The mixed JPEG is 655,339 bytes. Its largest legacy notification was
873,970 bytes. At 60 fps the metered allocation rate fell from
254.02 MiB/s to 2.27 MiB/s and total CPU from 24.7% to 16.1% of one
logical core. This is a reduction in bytes allocated. Allocation count
and peak RSS did not uniformly fall. For example, the third mixed
30 fps v1 run reached 71.09 MiB daemon RSS. The other three stayed
below 52 MiB. All four are included.

The 3,276,342-byte noise JPEG stresses the transport beyond the
normal SDK image budget. Its largest legacy line was 4,368,638 bytes.
In round 2 at 60 fps, main's live stream reset the connection
(`ECONNRESET`). The client log does not establish why. The harness
stopped before it could save per-request samples from that attempt.
It retained the seven earlier runs. We recorded the failed eighth
attempt from the log and ran the eight remaining attempts in the
original order. The binaries, payload and pacing did not change.

**No failed run was replaced.** The CSV includes its error and leaves
the missing measurements blank. Latency and resource summaries pool
completed attempts, so Noise 60 compares 90 measured seconds on main
with 120 on v1. Restricting both builds to the three complete pairs
gives p99 Stop times of 7.69 and 0.48 ms, versus 7.69 and 0.62 ms with
all completed runs. The concurrent MCP `get_config` p99 rose from 1.45
to 1.89 ms across the completed runs. The per-run data retains the
slower v1 round.

At 60 fps with noise and repeated interrupts, v1 used 42.25% of one
CPU, versus 80.38% on main. Requested heap allocation fell from
1,253.59 to 2.26 MiB/s. The eight slots are reused, and the metered
publisher starts with the JPEG already encoded. These numbers exclude
mapped pages, SDK image creation and a public edge's base64 conversion.
The v1 reader's sampled peak RSS increased from 26.48 to 34.99 MiB.

### Frame handoff

Handoff runs from the publisher to a validated private buffer in the
consumer. Sent/s uses a sampled source counter. Read/s counts delivered
frames over the measured interval. Small differences in sampling windows
can affect the rates. Rows without Stop use two 15-second attempts per build.

| Series, fps | Build | Complete | Sent/s | Read/s | Stale | Handoff (µs) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Mixed 30 with Stop | main | 4/4 | 30.00 | 29.96 | 0 | 2,961.4 / 3,862.4 / 7,538.9 |
| Mixed 30 with Stop | v1 | 4/4 | 30.00 | 29.52 | 0 | 1,519.0 / 2,316.6 / 3,558.0 |
| Mixed 60 with Stop | main | 4/4 | 60.00 | 59.93 | 0 | 2,829.7 / 3,914.0 / 6,518.3 |
| Mixed 60 with Stop | v1 | 4/4 | 60.00 | 58.92 | 0 | 1,554.8 / 2,408.0 / 3,699.8 |
| Noise 30 with Stop | main | 4/4 | 29.99 | 29.99 | 0 | 11,580.4 / 14,916.1 / 20,416.7 |
| Noise 30 with Stop | v1 | 4/4 | 29.99 | 28.35 | 0 | 5,534.8 / 7,856.6 / 11,412.4 |
| Noise 60 with Stop | main | 3/4 | 59.99 | 59.99 | 0 | 11,029.0 / 13,564.1 / 19,227.2 |
| Noise 60 with Stop | v1 | 4/4 | 60.02 | 56.87 | 0 | 5,485.0 / 7,817.5 / 11,834.2 |
| Mixed 30 | main | 2/2 | 29.99 | 30.00 | 0 | 2,565.2 / 3,165.8 / 3,849.1 |
| Mixed 30 | v1 | 2/2 | 29.99 | 30.00 | 0 | 1,488.8 / 2,060.7 / 2,782.8 |
| Mixed 60 | main | 2/2 | 60.00 | 60.00 | 0 | 2,604.5 / 3,313.9 / 3,910.6 |
| Mixed 60 | v1 | 2/2 | 59.99 | 60.00 | 0 | 1,504.5 / 2,159.5 / 3,158.8 |
| Noise 60 | main | 2/2 | 60.00 | 59.90 | 0 | 11,288.8 / 14,538.5 / 18,016.0 |
| Noise 60 | v1 | 2/2 | 59.96 | 60.00 | 0 | 5,873.5 / 9,146.4 / 13,136.4 |
| Mixed 60, 250 ms stall | main | 2/2 | 59.99 | 60.00 | 0 | 2,769.0 / 162,068.9 / 252,612.9 |
| Mixed 60, 250 ms stall | v1 | 2/2 | 60.01 | 52.00 | 240 | 1,531.1 / 35,750.1 / 118,396.8 |

With repeated interrupts, a pending preview can be discarded before
publication to the ring. V1 delivered 29.52 and 58.92 fps with the mixed
image, and 28.35 and 56.87 fps with noise. None of those losses came
from reading an overwritten slot.

With the mixed source and no interrupts, both builds delivered 30.00
and 60.00 fps in both rounds. At 60 fps, median frame handoff fell from
2.60 to 1.50 ms. The live ping p99 fell from 1.74 to 0.39 ms.

With noise at a continuous 60 fps, main delivered 59.90 fps and v1
delivered 60.00. Median handoff fell from 11.29 to 5.87 ms and combined
CPU from 82.3% to 46.9% of one logical core.

Pausing the consumer worker for 250 ms once per second left the publisher
running at 60 fps. V1 recovered 1,560 frames and rejected 240 overwritten
descriptors. Every accepted frame matched the source. The live ping p99
stayed at 0.39 ms. Main kept all 1,800 frames. Its p99 handoff was 253 ms
versus 118 ms for the frames v1 retained. These populations differ. Use
this ring for a fresh view. A lossless recorder needs its own retention
strategy.

### CPU, allocation traffic and memory

The first five pairs include repeated interrupts. Continuous runs omit
them. CPU is the sum across processes as a percentage of one logical core.
MiB/s counts bytes requested from the Rust allocator. The sampled RSS
peaks are in daemon / proxy / probe order. They can include the same
shared pages.

| Source, fps | Build | CPU % | Allocations/s | MiB/s | Peak RSS by role (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| No video | main | 5.7 | 13,017 | 4.1 | 50.6 / 28.8 / 4.2 |
| No video | v1 | 5.5 | 14,688 | 2.0 | 45.2 / 20.5 / 4.3 |
| Mixed 30 | main | 15.7 | 14,183 | 129.0 | 53.1 / 27.9 / 7.4 |
| Mixed 30 | v1 | 11.0 | 19,144 | 2.8 | 71.1 / 26.4 / 10.0 |
| Mixed 60 | main | 24.7 | 15,347 | 254.0 | 58.1 / 37.4 / 8.1 |
| Mixed 60 | v1 | 16.1 | 15,277 | 2.3 | 53.9 / 24.4 / 9.9 |
| Noise 30 | main | 45.1 | 14,180 | 628.8 | 75.4 / 28.2 / 22.4 |
| Noise 30 | v1 | 23.9 | 14,975 | 2.1 | 78.0 / 20.8 / 34.9 |
| Noise 60 | main | 80.4 | 15,349 | 1,253.6 | 75.4 / 28.1 / 26.5 |
| Noise 60 | v1 | 42.2 | 15,263 | 2.3 | 78.1 / 20.9 / 35.0 |
| Mixed 30 continuous | main | 13.2 | 12,186 | 128.9 | 53.3 / 28.0 / 6.5 |
| Mixed 30 continuous | v1 | 9.7 | 12,287 | 1.7 | 52.3 / 20.6 / 10.0 |
| Mixed 60 continuous | main | 21.8 | 13,359 | 254.0 | 53.1 / 28.2 / 6.7 |
| Mixed 60 continuous | v1 | 14.6 | 12,588 | 1.9 | 51.8 / 20.7 / 9.9 |
| Noise 60 continuous | main | 82.3 | 13,341 | 1,251.9 | 75.7 / 28.1 / 22.4 |
| Noise 60 continuous | v1 | 46.9 | 12,588 | 1.9 | 77.6 / 20.6 / 34.8 |
| Mixed 60, 250 ms stall | main | 21.6 | 13,329 | 254.0 | 53.0 / 28.1 / 17.5 |
| Mixed 60, 250 ms stall | v1 | 14.1 | 12,586 | 1.9 | 52.1 / 20.7 / 10.0 |

## Correctness checks

- **Model.** [EveryState and TLC](../../crates/cua-driver-live/models/daemon_lanes.md)
  each reached 8,481 distinct states at depth 25 with deadlock checking on.
  The base model passed. Each checker rejected all ten mutations for the
  expected property. This checks the modeled interleavings and fairness
  assumptions. It cannot bound a scheduler delay or establish Rust memory safety.
- **Linux.** Both driver crates passed Clippy with warnings denied. The
  default suite had 2,262 passes and the realtime suite had 2,263. Each
  had nine ignored tests and zero failures. Counts use the final result
  of each Cargo target, excluding nested telemetry test subprocesses.
  The [ring tests](../../crates/cua-driver-core/src/ipc/lanes/tests.rs)
  cover 1080p BGRA capacity, concurrent reuse with changing payloads,
  stale descriptors, malformed headers and reader death. The
  [actor tests](../../crates/cua-driver-live/src/transport/tests.rs)
  exercise Stop and cancellation while a one-byte pipe blocks the writer.
  The Linux byte-relay regression failed with separate descriptor and
  acknowledgement writes. It passed 20 consecutive runs with a single
  `sendmsg`. The real proxy recovery case then passed five standalone
  runs with its original timeouts.
  [Daemon tests](../../crates/cua-driver/tests/protocol_daemon_lanes_test.rs)
  check grant rejection before handoff, distinct sessions, manifest and
  policy restrictions, and mapping release on disconnect.
- **Real daemons.** [check.py](check.py) tested old clients with v1,
  v1 clients with old daemons and v1 at both ends. It checked CLI status,
  MCP, text-only calls, packed clients and EOF. (Daemons from before v1 are no
  longer supported, so check.py now tests one build.) Killing one of two MCP
  clients released only its mapping and descriptor. The survivor could
  still call `get_config`. Killing the daemon produced EOF for a reader
  holding a sealed, unlinked, read-only mode-0600 memfd. Releasing the
  final view removed it from the reader's memory map.
- **Private X11.** [check_x11.py](check_x11.py) used a GTK fixture with
  a 600 × 400 window. The frame read through the passed descriptor matched
  all 8,216 bytes of the decoded public MCP screenshot in three release runs.
  The native reply carried no duplicate base64 image. Text-only MCP
  suppressed a requested image.
  A repaint and a modal dialog exercised focus, window sets, frame, interruption
  and Stop events. The fixture ran under Xvfb without keyboard or mouse input.
- **macOS.** In a detached checkout of the measured revision, the realtime
  release build and both Clippy runs passed. The default driver suite plus
  the core lane tests had 604 passes and 18 ignored tests. The combined
  realtime suite had 2,235 passes, 20 ignored tests and 13 failures in
  sandboxed Python perception fixtures. The same 13 failures reproduced
  on main. This host has an `xcrun` shim at `/usr/bin/python3` and its
  Command Line Tools interpreter outside the fixture's approved roots.
  No permissions were widened. A separate daemon-death check confirmed
  a 67,174,400-byte mode-0600 mapping with zero links and read-only access,
  followed by EOF and unmapping.
- **Windows.** Both default and realtime all-target checks passed for
  `x86_64-pc-windows-gnu`.
  The mapping and DACL tests were cross-compiled only. A Windows host is
  still needed to exercise named-pipe identity and mapping lifetime at runtime.

## What the experiment measures

The two variants use the same Linux host, local endpoint type, release
profile, experimental realtime feature, transport workload and consumer.
Each run starts a new daemon in a private temporary home. Display,
Wayland and session bus connections are absent during timing. No timing
run captures a user desktop or sends input.

### Single calls

[run.py](run.py) times uninstrumented binaries. Each of four rounds
includes 50 untimed iterations and 2,000 timed iterations of four calls.

- **Socket** sends `get_config` and reads the parsed result. Main opens,
  calls and closes its one-shot Unix socket. V1 uses a connection that
  already completed `session_begin` and `initialize`.
- **MCP** sends the same call through a running `mcp --socket` process.
  This includes both stdio and daemon transport.
- **Ping** uses the same stdio process. Main can answer locally. V1
  forwards the request to the session that owns protocol negotiation.
- **Direct** sends `get_config` through `mcp --direct --legacy-mcp`.
  This isolates the SDK adapter path that cloned the inventory twice.
  The main socket proxy already cached its translated inventory.

A separate series starts a full `cua-driver call get_config '{}' --socket …`
process on each call. Each round includes three warmups and 100 measured
processes. Those timings include process startup, negotiation, output,
ownership cleanup and exit. The harness checks the exit status and output.
The socket and MCP series require successful structured tool results.

### Cost per call

The separate admission series uses the instrumented builds with the video
source off. Each round runs each path on its own for 1,000 validated calls
after 50 warmups, scheduling one every 5 ms. It measures all the work
for `get_config`, including JSON, SDK dispatch and response handling.
Counters bracket the entire batch, starting after warmup and ending after
the last reply. The cost includes background work and the sampler.
Divide the deltas by completed calls. Direct counts one process. MCP
counts both the proxy and daemon. The uninstrumented series above is the
source for latency comparisons.

### Concurrent control and video

[build.py](build.py) exports each pinned revision, checks the external
path dependencies and injects two test hooks into the temporary export.
The production source and CLI have no replay option. [feed.rs](feed.rs)
replaces the camera at the existing latest-preview publisher. A parsed
`computer` wait requests 500 ms and the hook substitutes a cancellable
two-second future. This keeps the action slot occupied without a platform
operation. The actor, Stop handling, registry, JSON framing, socket, frame
handoff, ownership and cleanup paths run in the real binary.

Each publisher reuses a prebuilt SDK-style image with a base64 JPEG payload.
The source timestamp is taken just before publication. Camera capture, JPEG
compression and the initial SDK base64 creation are outside the measurement.
The legacy path sends the complete image as JSON. V1 decodes the SDK image
on its media worker and publishes the JPEG to the ring. There is still one
base64 decode at that boundary. A native byte producer can call
`FrameWriter::publish` directly. Conversion back to public MCP is tested
separately. Neither the legacy camera's 1,024-pixel request nor its 80 ms
minimum read interval was changed for this replay.

[probe.rs](probe.rs) is the same Rust client executable in both cases.
It negotiates the released packed stream or the native live session,
subscribes to previews and issues pings every 10.103 ms. A second process
runs `mcp --socket` and receives a `get_config` every 50.313 ms. The
different periods move the calls through different phases of the frame
cycle. Every tenth ping cycle schedules a wait and the following cycle
sends a real `computer({"stop":true})` request. The probe requires all
measured pings and Stops to return, with a matching `-32800` interrupted
receipt for each wait. It checks increasing sample times and generations.
The continuous series omits the wait and Stop.

The socket reader parses every JSON line. Each client has a separate
bounded worker for frame recovery. The legacy worker decodes base64 and
the v1 worker copies from a read-only mapping. Frame handoff ends when
the consumer has private bytes, before the byte comparison with the
fixture. The comparison still contributes to CPU and memory use. The
same JPEG is reused within a run, so the separate changing-payload
[ring test](../../crates/cua-driver-core/src/ipc/lanes/tests.rs) checks for
mixed generations. Full worker queues, incorrect pixels and lost control
receipts fail the run. A stale slot is counted and skipped. The probe
keeps reading for 250 ms beyond the measurement interval to drain the last
publication. Wire sizes are maxima across observed frames, including the
newline on a complete line. V1 uses the sender's compact serialization of
the decoded record for that count.

### Sampling

The loaded series has a two-second warmup. Each pair alternates which
revision runs first across rounds. Timestamps use the host monotonic clock.
The pooled percentiles use nearest rank on all raw nanosecond samples
before rounding to 0.1 µs. There is no outlier filtering. Frame rates
divide delivered samples by the full measured interval. Source rates use
the daemon's sampled publisher counter. A preview can be superseded before
it reaches the ring. Stop can invalidate an in-flight preview. A stale
descriptor is a separate loss after publication to the ring.

[stats.rs](stats.rs) samples process CPU time, Rust allocation counters and
Linux VmRSS every 100 ms. CPU is percent of one logical CPU. Allocation
traffic counts requested sizes for allocations, zeroed allocations and
the new size of reallocations. It excludes direct native allocations and
mapped pages. The counters cannot measure live heap size. The video
harness counts the daemon, registry proxy and probe,
excluding the Python supervisor. Sampled peak RSS is reported separately
for each process because a shared page can be resident in two processes.
The allocator counters themselves cost CPU on both builds. The no-video
run measures their contribution alongside ordinary traffic.

This was a shared x86-64 KVM guest running Linux 6.8.0-151-generic with
eight visible vCPUs (Intel i7-7700), Rust 1.97.1 and Python 3.12.3.
The shared runner adjusts CPU quota and memory pressure dynamically.
A tail sample can include scheduling delays. These distributions describe
this host and workload. They do not establish a hard response deadline.

## Reproduce on Linux

Use a checkout containing these scripts and the two commits. Start from the
repository root. The commands below assume the shared host's `agent-box` and
`agent-test` runners. On a dedicated build host run the same commands in
an isolated environment. The X11 test needs a private `xvfb-run` display,
Openbox, a session bus and Python GI with GTK 3.

```sh
set -eu
df -h /
script=libs/cua-driver/rust/scripts/daemon-lanes
out=$(mktemp -d "$PWD/.lane-replay.XXXXXXXX")
export CARGO_TARGET_DIR="$PWD/libs/cua-driver/rust/target"
main=dafa3ed31d7c11495f613eb145474296e55cfb38
v1=97d03240b31b88e5a5e53c60c83ed4a400abd0a2

agent-box run python3 -B "$script/build.py" "$main" "$out/main-idle" --plain
agent-box run python3 -B "$script/build.py" "$v1" "$out/v1-idle" --plain
agent-box run python3 -B "$script/build.py" "$main" "$out/main-video"
agent-box run python3 -B "$script/build.py" "$v1" "$out/v1-video" --probe
agent-test run python3 -B "$script/check.py" "$out/v1-idle/cua-driver"
agent-test gui python3 -B "$script/check_x11.py" "$out/v1-idle/cua-driver"

agent-box run python3 -B "$script/run.py" \
    "$out/main-idle/cua-driver" "$out/v1-idle/cua-driver" "$out/idle.json" \
    --idle --rounds 4 --samples 2000 --cli-samples 100
agent-box run python3 -B "$script/run.py" \
    "$out/main-video/cua-driver" "$out/v1-video/cua-driver" "$out/admission.json" \
    --admission --rounds 4 --samples 1000
replay_video() {
    result=$1
    shift
    agent-box run python3 -B "$script/run.py" \
        "$out/main-video/cua-driver" "$out/v1-video/cua-driver" "$out/$result.json" \
        --probe "$out/v1-video/lane-probe" "$@"
}
replay_video mixed --fixture mixed --rounds 4 --seconds 30 --rates 0 30 60
replay_video noise --fixture noise --rounds 4 --seconds 30 --rates 30 60
replay_video continuous --continuous --fixture mixed --rounds 2 --seconds 15 --rates 30 60
replay_video stalled --continuous --fixture mixed --rounds 2 --seconds 15 --rates 60 --pause-ms 250
replay_video noise-continuous --continuous --fixture noise --rounds 2 --seconds 15 --rates 60
python3 -B "$script/summarize.py" "$out/measurements.csv" \
    "$out/idle.json" "$out/admission.json" "$out/mixed.json" "$out/noise.json" "$out/continuous.json" \
    "$out/stalled.json" "$out/noise-continuous.json"
```

The harness records a failed probe, completes its scheduled pairs,
then exits nonzero. With `set -e`, inspect the recorded failure before
running the remaining series. Keep the failed row. The summary script
rejects a missing rate, round or build in a comparison.

The exports use the workspace's pinned Rust toolchain and lockfile.
The two release builds use LTO off and 16 codegen units to fit the shared
runner, in place of the distribution profile's fat LTO and single unit.
The synthetic executable is built under a separate name and copied only
to the specified output. Use the plain build for compatibility checks.
Keep the raw JSON files for reanalysis. Delete the temporary output and
any build target created solely for this experiment when finished.

Run the model commands from [the model notes](../../crates/cua-driver-live/models/daemon_lanes.md).
For the Rust checks on Linux, start in `libs/cua-driver/rust`. The host
has the Windows GNU target and MinGW installed.

```sh
set -eu
df -h /
host_cargo() {
    agent-box run env CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 \
        CARGO_INCREMENTAL=0 cargo "$@"
}
check_driver() {
    host_cargo clippy --locked -p cua-driver-core -p cua-driver \
        --all-targets --no-deps "$@" -- -D warnings
    host_cargo test --locked -p cua-driver-core -p cua-driver \
        --no-fail-fast "$@" -- --test-threads=1
    agent-box run cargo check --locked --target x86_64-pc-windows-gnu \
        -p cua-driver-core -p cua-driver --all-targets "$@"
}
check_driver
check_driver --features experimental-realtime
```
