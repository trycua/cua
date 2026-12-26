---
title: Reclaim idle memory from running VZ microVMs
authors:
  - taylorcjensen
created: 2026-12-21
last_updated: 2026-12-21
status: review
discussion: https://github.com/trycua/cua/issues/9983
rfc_pr: https://github.com/trycua/cua/pull/9984
implementation: []
supersedes:
superseded_by:
---

# RFC: Reclaim idle memory from running VZ microVMs

## Summary

Should Cua let an active Linux microVM on macOS return idle pages between tasks?
Try it first behind an opt-in switch. Have guest init report a small set of memory
counters, and let the VZ monitor adjust the existing balloon. Keep the configured
maximum available for bursts. Decide whether to enable it by default **after**
measuring both host reuse and guest latency.

## Motivation

A browser session can survive many short, memory-heavy tasks. Deleting a large
tmpfs file frees pages in Linux, but the host may still have dirty pages backing
them. Stopping the guest loses the live session. Configuring less memory up front
limits the next task too.

There is a measurement trap here. Cua's [VM density study](../../libs/cua/bench/spaces-startup/results-vm-density.md)
reported no footprint reduction in a Lima balloon trial. A [Lima discussion](https://github.com/lima-vm/lima/issues/4220#issuecomment-7332074001)
suggests looking beyond footprint. In a local Cua trial the dirty column changed
even when the footprint barely moved. That is a reason to test reuse, not to
assume an equivalent amount of RAM is immediately free.

## Goals

- Let a guest return sustained unused capacity without rebooting or losing a session.
- Protect interactive latency, the guest page cache and short allocation bursts.
- Fail back to the configured maximum when observations are missing or ambiguous.

## Non-goals

Do not change the configured size, promise overcommit, resize disks, change
suspend semantics, or coordinate memory among VMs. Leave other backends alone.

## Terminology

The **maximum** is the VM's configured RAM. The **target** is the memory the
monitor asks VZ to leave in the guest. A smaller target inflates the balloon.
Setting a target is asynchronous; it is not evidence of guest or host reclaim.

## Current state

[The VZ monitor](../../libs/cua/vz/Sources/cua-vz/main.swift) configures a
traditional virtio balloon. [Guest init](../../libs/cua/crates/cua-microvm-init/src/main.rs)
already serves a [local vsock protocol](../../libs/cua/crates/cua-microvm-init/src/lib.rs).
The monitor needs a safe signal of guest headroom and an indication that the
driver actually responded. Linux `MemTotal` alone need not move during inflation.

## Proposal

### Guest signal

Add an optional, read-only request to guest init. No arguments, arbitrary paths,
command strings or environment. Return a bounded, versioned response containing:

- `free_kib` and `available_kib` from `/proc/meminfo`;
- whether the balloon driver negotiated emergency deflation on OOM;
- a way to confirm progress, for example cumulative inflation and deflation
  counters with explicit page units, if the kernel exposes them.

Read these directly in init. Do not invoke a shell or depend on image tools.
Use a backward-compatible capability check. If the guest lacks support, leave
the target at maximum and stop probing for that boot. Absent or ambiguous
driver support must never authorize inflation. Emergency deflation is a last
resort, not the response to ordinary load.

### Monitor policy

Keep policy local to `cua-vz`. Serialize VZ device access on the VM queue;
perform bounded I/O off that queue, with one sample in flight. Start at the
maximum. For an initial experiment with a 6144 MiB guest:

1. Sample once per second. On timeout, low headroom, a rapid drop in available
   memory or unexplained deflation, request the maximum immediately. Use a
   watchdog independent of the response. Back off on persistent failures.
2. After sustained spare capacity, consider the smaller of free memory above
   a burst reserve and available memory above a larger reserve. Using both
   avoids treating reclaimable cache as completely free. If neither reserve
   would be crossed, lower the target by at most 1024 MiB in aligned steps.
3. Require evidence of driver progress and fresh headroom before another step.
   Never spend the same free pages twice. Restore the maximum if the device
   stalls. Use a floor and separate thresholds for reclaim and expansion.
4. Invalidate pending replies on pause, save, restore and teardown. Request
   the maximum before pause/save and again on resume/restore. If the guest or
   host cannot do so safely, exclude that lifecycle from the trial. Recheck
   capabilities after restore. Disabling the policy must undo the target.

For reproducibility, the prototype used eight quiet samples before the first
step, 1536 MiB free and 2048 MiB available reserves, and a 2560 MiB floor. It
requested the maximum below 768 MiB free or 1280 MiB available, or on a drop
of at least 384 MiB beyond expected inflation. These are trial parameters for
one guest size, not proposed defaults for arbitrary VMs.

## Alternatives considered

- **Native free-page reporting:** preferable if supported and effective across
  the host/guest matrix. Test it before committing to a new polling protocol.
- **Fixed smaller VM or fixed balloon:** simple, but limits bursts regardless
  of guest demand. Host pressure alone also cannot identify guest headroom.
- **Poll through general exec:** useful in a trusted lab, but runs code in
  the user's image, incurs process churn and could affect activity tracking.
  Do not ship that transport. A negotiated guest notification could eventually
  reduce wakeups if measurements warrant it.

## Compatibility and migration

Ship the guest capability independently. New init with an old monitor should
be inert. A new monitor must leave old guests alone. Start the experiment off
by default, only for tested configurations. No persisted target, image rebuild
requirement for existing users, or change to public memory size semantics.
Retain an opt-out if this later becomes a default.

## Security, privacy, and telemetry

Keep the request on the existing local control channel. No new host permission,
listener or analytics. Bound response bytes and time; reject malformed, stale,
overflowing or impossible values. A guest can lie: clamp each target to that
VM's bounds and never use a sample to permit new host allocations. Do not log
raw replies, process lists, guest contents or command lines.

## Implementation plan

1. Add an opt-in benchmark with a disabled control and host and guest measures.
2. If native reporting falls short, review the typed request, capability
   negotiation and old/new compatibility tests in isolation.
3. Test the controller against recorded traces before enabling an experimental
   VZ integration. Require a separate decision before changing defaults.

## Test and acceptance plan

**Feasibility only.** On an Apple M5 Max running macOS 27.2.1, a prototype using
an unprivileged probe in a trusted Debian guest produced the following sequence.
It inferred settling from available memory rather than reading acknowledgments.
It did not implement the proposed init extension.

1. Boot a 6144 MiB guest and desktop. Write 3600 MiB of random data to tmpfs,
   unlink it, and sample the corresponding Virtualization VM service, not the
   Swift launcher. The first `TOTAL` row's dirty column in `vmmap -summary`
   read 4.1G after unlink and 2.1G during reclaim.
2. Open a local page in Firefox. At a 3072 MiB target, dirty read 1.1G while
   resident was still 4.5G. These are snapshots, not a claim of free capacity.
3. Allocate eight 448 MiB chunks at 550 ms intervals and hold them briefly.
   The target returned to 6144 MiB. After release, Firefox navigated to a
   second page; `oom_kill` and `allocstall_normal` stayed at zero. A separate
   abrupt allocation under a manually reduced target caused direct reclaim
   stalls, so a gradual allocation passing is not enough.

**Before enabling by default:**

- Repeat with and without reclaim on supported OS, guest kernel and memory
  sizes. Compare host dirty, reusable, compressed and swapped pages, and verify
  actual reuse by another workload on a dedicated test host. Track guest
  counters, CPU wakeups, browser navigation and allocation tail latency.
- Cover one-shot bursts, cache-heavy workloads, idle and multiple VMs, missing
  features, incomplete inflation, malformed or delayed samples, stalled reads,
  disabled policy, old init, pause/resume, save/restore and stop during a probe.
- Require measurable host benefit, no additional OOMs or lost sessions, no
  false activity that prevents idle shutdown, and an agreed latency budget
  against controls. Publish results and keep the default off if a gate fails.

## Unresolved questions

- Can supported VZ versions report unused pages without a new init operation?
- Which existing mechanism should negotiate support and gate the experiment?
- What latency budget and burst reserve are acceptable by guest size and workload?

## Decision record

Pending review in [#9983](https://github.com/trycua/cua/issues/9983).
