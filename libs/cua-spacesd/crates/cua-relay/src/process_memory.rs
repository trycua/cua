// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The relay's memory: its resident set size and its container's limit for
//! `/metrics`, and the client stream budget that keeps worst-case buffering
//! under that limit.
//!
//! Each client stream can hold up to its yamux receive window (256 KiB)
//! plus the HTTP and WebSocket buffers on the way to a client that reads
//! slowly. The relay sets the size of each of those buffers itself
//! (`server.rs`, `COMPUTER_*` and `CLIENT_HTTP2_SEND_BYTES`): with a library's
//! defaults a gRPC response nobody read took 2.9 MB, and a budget that counts
//! streams bounds nothing.
//! `examples/slow_streams.rs` measures every kind of stream.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Worst-case bytes one client stream buffers, with margin over the largest
/// measured (`examples/slow_streams.rs`).
pub const STREAM_WORST_CASE_BYTES: u64 = 768 * 1024;

/// Share of the memory limit client stream buffers may take; the rest is
/// the relay's own state (directory, devices, audit log, mesh registry),
/// mesh connections and allocator overhead.
const STREAM_SHARE_PERCENT: u64 = 50;

/// Stream budget bounds: never below a handful (a tiny limit still serves
/// someone), never above the old fixed default.
const MIN_STREAMS: u64 = 64;
const MAX_STREAMS: u64 = 4096;

/// Streams an HTTP/2 upload counts for, beside itself, until it is finished.
/// Its client may send 1 MiB ahead of the computer (hyper's default window,
/// kept: a distant client needs it), which no other stream can hold.
const UPLOAD_EXTRA: u64 = 2;

/// Places an account may always take, while the budget has any: one part in
/// this many, and at least [`MIN_SHARE`]. Past it, it takes only what leaves
/// half of the budget to the others, so that no account alone, nor a few
/// together, can keep the rest from opening a stream.
const SHARES: u64 = 16;
const MIN_SHARE: u64 = 8;

/// The relay's client streams: how many may be open, and whose they are. A
/// stream is the account's whose computer it goes to.
#[derive(Debug)]
pub(crate) struct StreamBudget {
    max: u64,
    share: u64,
    taken: Mutex<Taken>,
}

#[derive(Debug, Default)]
struct Taken {
    streams: u64,
    places: u64,
    /// By account. One without any is not here.
    accounts: HashMap<Arc<str>, u64>,
}

/// Why there is no place for a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoPlace {
    /// The account has its share, and others need the rest.
    Account,
    /// The whole budget is taken.
    Relay,
}

impl StreamBudget {
    pub(crate) fn new(max: u64) -> Self {
        Self {
            max,
            share: (max / SHARES).max(MIN_SHARE),
            taken: Mutex::default(),
        }
    }

    fn taken(&self) -> MutexGuard<'_, Taken> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Client streams open now.
    pub(crate) fn open(&self) -> u64 {
        self.taken().streams
    }

    /// What they take of the budget.
    pub(crate) fn used(&self) -> u64 {
        self.taken().places
    }

    /// Places for one more stream of `account`. The second part is for an
    /// `upload`, until its body has been sent on. What does not fit takes
    /// nothing, at no moment: refusals never keep another stream out.
    pub(crate) fn take(
        self: &Arc<Self>,
        account: &str,
        upload: bool,
    ) -> Result<(InBudget, Option<InBudget>), NoPlace> {
        let extra = if upload { UPLOAD_EXTRA } else { 0 };
        let mut taken = self.taken();
        let places = taken.places + 1 + extra;
        if places > self.max {
            return Err(NoPlace::Relay);
        }
        let (account, had) = match taken.accounts.get_key_value(account) {
            Some((account, had)) => (account.clone(), *had),
            None => (account.into(), 0),
        };
        let has = had + 1 + extra;
        if has > self.share && places > self.max / 2 {
            return Err(NoPlace::Account);
        }
        taken.streams += 1;
        taken.places = places;
        taken.accounts.insert(account.clone(), has);
        drop(taken);
        let part = |streams, places| InBudget {
            budget: self.clone(),
            account: account.clone(),
            streams,
            places,
        };
        Ok((part(1, 1), upload.then(|| part(0, UPLOAD_EXTRA))))
    }
}

/// Places in a [`StreamBudget`], until dropped.
#[derive(Debug)]
pub(crate) struct InBudget {
    budget: Arc<StreamBudget>,
    account: Arc<str>,
    streams: u64,
    places: u64,
}

impl Drop for InBudget {
    fn drop(&mut self) {
        let mut taken = self.budget.taken();
        taken.streams -= self.streams;
        taken.places -= self.places;
        if let Some(has) = taken.accounts.get_mut(&self.account) {
            *has -= self.places;
            if *has == 0 {
                taken.accounts.remove(&self.account);
            }
        }
    }
}

/// The client stream budget for a container memory limit of `limit` bytes.
pub fn stream_budget_for(limit: u64) -> u64 {
    (limit / 100 * STREAM_SHARE_PERCENT / STREAM_WORST_CASE_BYTES).clamp(MIN_STREAMS, MAX_STREAMS)
}

/// The client stream budget the relay runs with: the operator's explicit
/// value as is (including one above the derived budget; that is their
/// decision), else derived from the container memory limit, else the old
/// fixed default of [`MAX_STREAMS`].
pub fn resolve_stream_budget(explicit: Option<u64>, memory_limit: Option<u64>) -> u64 {
    explicit.unwrap_or_else(|| {
        memory_limit.map_or_else(
            || {
                #[cfg(target_os = "linux")]
                tracing::warn!(
                    max_global_streams = MAX_STREAMS,
                    "no cgroup memory limit found at /sys/fs/cgroup; the client stream budget is the fixed default (set CUA_RELAY_MAX_GLOBAL_STREAMS to size it)"
                );
                MAX_STREAMS
            },
            stream_budget_for,
        )
    })
}

/// The memory limit of the relay's cgroup (v2 `memory.max`, or v1
/// `memory.limit_in_bytes`), in bytes; `None` without one.
pub fn cgroup_memory_limit() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let raw = read("/sys/fs/cgroup/memory.max")
        .or_else(|| read("/sys/fs/cgroup/memory/memory.limit_in_bytes"))?;
    parse_limit(&raw)
}

fn parse_limit(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw == "max" {
        return None;
    }
    let bytes: u64 = raw.parse().ok()?;
    // cgroup v1 reports "no limit" as a huge page-aligned number.
    (bytes < 1 << 50).then_some(bytes)
}

/// The process's resident set size, in bytes (Linux).
pub fn resident_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // statm: size resident shared ... in pages.
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages * u64::try_from(page).ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Set once the binary runs on jemalloc ([`use_jemalloc`]).
#[cfg(all(unix, feature = "jemalloc"))]
static JEMALLOC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by the `cua-relay` binary, whose global allocator is jemalloc:
/// starts jemalloc's background thread, which returns freed pages to the
/// system on a timer even while the relay is idle, and turns on the
/// `cua_relay_heap_*` gauges.
///
/// Why not the system allocator: the relay frees a lot from many threads
/// (each reconnect, every registry write, every network map pass), and
/// glibc malloc kept most of it in fragmented per-thread arenas. On 20 Nov
/// 2026 relay.cua.ai held ~3 GiB after 5 h with 30 open streams and no
/// table growing. The gauges tell the two apart from now on: a real leak
/// grows `cua_relay_heap_allocated_bytes`; fragmentation grows only the
/// gap between it and `cua_relay_process_resident_bytes`.
#[cfg(all(unix, feature = "jemalloc"))]
pub fn use_jemalloc() {
    // Background purging is a Linux feature of jemalloc; elsewhere the
    // purge happens on allocator activity instead.
    if let Err(e) = tikv_jemalloc_ctl::background_thread::write(true) {
        tracing::debug!(%e, "jemalloc background thread not available");
    }
    JEMALLOC.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// jemalloc's own view: bytes in live allocations, bytes in pages it holds
/// resident, and bytes of address space it keeps mapped for reuse.
#[cfg(all(unix, feature = "jemalloc"))]
fn heap_stats() -> Option<(u64, u64, u64)> {
    use tikv_jemalloc_ctl::{epoch, stats};
    if !JEMALLOC.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    epoch::advance().ok()?;
    Some((
        stats::allocated::read().ok()? as u64,
        stats::resident::read().ok()? as u64,
        stats::retained::read().ok()? as u64,
    ))
}
#[cfg(not(all(unix, feature = "jemalloc")))]
fn heap_stats() -> Option<(u64, u64, u64)> {
    None
}

/// Prometheus text for the memory gauges (those the platform reports).
pub(crate) fn metrics() -> String {
    let mut out = String::new();
    if let Some((allocated, resident, retained)) = heap_stats() {
        out.push_str(&format!(
            "# HELP cua_relay_heap_allocated_bytes Bytes in live heap allocations (jemalloc).\n\
             # TYPE cua_relay_heap_allocated_bytes gauge\n\
             cua_relay_heap_allocated_bytes {allocated}\n\
             # HELP cua_relay_heap_resident_bytes Bytes in pages the allocator holds resident (jemalloc).\n\
             # TYPE cua_relay_heap_resident_bytes gauge\n\
             cua_relay_heap_resident_bytes {resident}\n\
             # HELP cua_relay_heap_retained_bytes Address space the allocator keeps mapped for reuse, not resident (jemalloc).\n\
             # TYPE cua_relay_heap_retained_bytes gauge\n\
             cua_relay_heap_retained_bytes {retained}\n"
        ));
    }
    if let Some(rss) = resident_bytes() {
        out.push_str(&format!(
            "# HELP cua_relay_process_resident_bytes Resident set size of the relay process.\n\
             # TYPE cua_relay_process_resident_bytes gauge\n\
             cua_relay_process_resident_bytes {rss}\n"
        ));
    }
    if let Some(limit) = cgroup_memory_limit() {
        out.push_str(&format!(
            "# HELP cua_relay_memory_limit_bytes Memory limit of the relay's container.\n\
             # TYPE cua_relay_memory_limit_bytes gauge\n\
             cua_relay_memory_limit_bytes {limit}\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_keeps_worst_case_buffers_within_half_the_limit() {
        for gib in [1u64, 2, 4, 8] {
            let limit = gib << 30;
            let budget = stream_budget_for(limit);
            assert!(
                budget * STREAM_WORST_CASE_BYTES <= limit / 2,
                "{gib} GiB: {budget}"
            );
        }
        assert_eq!(stream_budget_for(2 << 30), 1365);
        assert_eq!(stream_budget_for(4 << 30), 2730);
        assert_eq!(
            stream_budget_for(64 << 30),
            4096,
            "capped at the old default"
        );
        assert_eq!(stream_budget_for(16 << 20), 64, "floor");
    }

    #[test]
    fn the_budget_is_explicit_then_derived_then_the_default() {
        assert_eq!(resolve_stream_budget(Some(100), Some(4 << 30)), 100);
        assert_eq!(
            resolve_stream_budget(Some(9000), Some(4 << 30)),
            9000,
            "explicit is taken as is"
        );
        assert_eq!(resolve_stream_budget(Some(7), None), 7);
        assert_eq!(resolve_stream_budget(None, Some(4 << 30)), 2730);
        assert_eq!(resolve_stream_budget(None, Some(512 << 20)), 341);
        assert_eq!(resolve_stream_budget(None, None), 4096, "no limit");
    }

    #[test]
    fn an_upload_takes_more_of_the_budget_until_it_is_finished() {
        let budget = Arc::new(StreamBudget::new(4));
        let (stream, upload) = budget.take("ada", true).unwrap();
        assert!(upload.is_some());
        assert_eq!((budget.open(), budget.used()), (1, 3));
        assert_eq!(budget.take("ada", true).unwrap_err(), NoPlace::Relay);
        let (_plain, none) = budget.take("ada", false).unwrap();
        assert!(none.is_none());
        drop(upload);
        assert_eq!((budget.open(), budget.used()), (2, 2));
        drop(stream);
        assert_eq!((budget.open(), budget.used()), (1, 1));
    }

    #[test]
    fn a_few_accounts_cannot_take_every_place() {
        const MAX: u64 = 640;
        let budget = Arc::new(StreamBudget::new(MAX));
        let all_of = |account: &str| {
            let mut has = Vec::new();
            let full = loop {
                match budget.take(account, true) {
                    Ok(places) => has.push(places),
                    Err(full) => break full,
                }
            };
            (has, full)
        };
        // Alone, an account may take half.
        let (greedy, full) = all_of("greedy");
        assert_eq!(full, NoPlace::Account);
        assert!((MAX / 2 - 2..=MAX / 2).contains(&budget.used()));
        // Each of the next has its share, and there is still room.
        let more: Vec<_> = (0..4).map(|n| all_of(&format!("greedy-{n}"))).collect();
        for (has, full) in &more {
            assert_eq!(*full, NoPlace::Account);
            assert_eq!(has.len() as u64, MAX / SHARES / 3);
        }
        let other = budget.take("other", true).unwrap();
        drop((greedy, more, other));
        assert_eq!((budget.open(), budget.used()), (0, 0));
        assert!(budget.taken().accounts.is_empty());
    }

    /// A refusal used to be counted before it was refused: a burst of them
    /// kept out streams there was room for.
    #[test]
    fn what_is_refused_never_keeps_out_what_fits() {
        let budget = Arc::new(StreamBudget::new(4));
        let _held: Vec<_> = (0..3).map(|_| budget.take("ada", false).unwrap()).collect();
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    for _ in 0..50_000 {
                        assert!(budget.take("burst", true).is_err());
                    }
                });
            }
            for _ in 0..50_000 {
                budget.take("ada", false).expect("the last place is free");
            }
        });
    }

    #[test]
    fn cgroup_limits_parse() {
        assert_eq!(parse_limit("4294967296\n"), Some(4 << 30));
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("9223372036854771712"), None, "v1 unlimited");
        assert_eq!(parse_limit("garbage"), None);
    }

    #[test]
    fn metrics_are_prometheus_text() {
        for line in metrics().lines().filter(|l| !l.starts_with('#')) {
            let (name, value) = line.split_once(' ').expect("name value");
            assert!(name.starts_with("cua_relay_"), "{line}");
            value.parse::<u64>().expect("a byte count");
        }
        #[cfg(target_os = "linux")]
        assert!(resident_bytes().unwrap() > 0);
    }
}
