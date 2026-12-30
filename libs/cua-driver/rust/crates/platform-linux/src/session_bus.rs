// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session D-Bus address auto-discovery for out-of-session daemons.
//!
//! AT-SPI is reached entirely over the **session** bus (see [`crate::a11y`] and
//! [`crate::atspi`]): the accessibility-bus launcher, every toolkit's AT-SPI
//! bridge, and `EditableText.insertText` all connect via
//! `zbus::Connection::session()`, which resolves the bus from
//! `DBUS_SESSION_BUS_ADDRESS`.
//!
//! When the daemon is started *inside* the desktop session that variable is
//! already exported. But when it is started **outside** it — a container
//! entrypoint, a headless box, `runuser`/`su` into the desktop user, or a
//! systemd *system* unit — `DBUS_SESSION_BUS_ADDRESS` is unset. Then
//! `Connection::session()` has nothing to connect to, the AT-SPI registry walk
//! comes back empty, and `get_window_state` reports every window as having no
//! elements. This is the single most common reason AT-SPI "silently does
//! nothing" on Linux, and it is exactly the failure seen driving cua-driver in
//! the XFCE-in-a-container test rig (the VNC session runs an ad-hoc bus whose
//! address only that session's processes know).
//!
//! [`ensure_session_bus_discovered`] recovers the address the same way
//! [`crate::xauth`] recovers the X11 auth cookie: it prefers the standard
//! systemd user-bus socket at `/run/user/<uid>/bus`, and otherwise reads
//! `DBUS_SESSION_BUS_ADDRESS` out of a running desktop-session process's
//! `/proc/<pid>/environ`, exporting it before the first session-bus connect.
//! It is a no-op when the variable is already set. Until a bus is found it
//! looks again on each call, so a daemon that asked before the desktop
//! session was up still adopts the bus once it is.

use futures_util::StreamExt as _;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// AT-SPI event streams, portal sessions and input gates outlive individual
/// calls (and sometimes the runtime of an SDK client). Drive their connections
/// on one lazy executor, also available to standalone synchronous callers.
pub(crate) fn runtime() -> &'static Runtime {
    static BUS: LazyLock<Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("cua-session-bus")
            .enable_all()
            .build()
            .expect("start Linux session bus worker")
    });
    &BUS
}

/// One-shot calls borrow the caller's scheduler. A single-threaded Tokio
/// host cannot yield its worker to block_in_place, so only that case needs a
/// scoped thread. Do not retain the caller's handle or connection.
pub(crate) fn run<T: Send>(
    work: impl std::future::Future<Output = anyhow::Result<T>> + Send,
) -> anyhow::Result<T> {
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match Handle::try_current() {
                Ok(host) if host.runtime_flavor() == RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| host.block_on(work))
                }
                Ok(_) => std::thread::scope(|scope| {
                    scope
                        .spawn(|| runtime().block_on(work))
                        .join()
                        .map_err(|_| anyhow::anyhow!("D-Bus worker panicked"))?
                }),
                Err(_) => runtime().block_on(work),
            }
        }));
    result.map_err(|_| anyhow::anyhow!("D-Bus call panicked"))?
}

/// Check a well-known bus name without starting the service or requesting
/// consent. Keep the connection local to the caller's runtime.
pub(crate) fn has_owner(name: &str, budget: std::time::Duration) -> anyhow::Result<bool> {
    run(async {
        tokio::time::timeout(budget, async {
            let connection = zbus::Connection::session().await?;
            let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
            Ok(dbus.name_has_owner(name.try_into()?).await?)
        })
        .await
        .map_err(|_| anyhow::anyhow!("{name} availability probe timed out"))?
    })
}

/// How long a wait trusts a subscribed sender to announce its change before it
/// looks for itself: some toolkits change an object without a signal.
const MISSED_SIGNAL: Duration = Duration::from_millis(100);

/// The signals of one match rule, as reasons to read a fact again. Only those
/// sent after [`Signals::subscribe`] count, and a burst counts once, so
/// subscribe before the first read of the fact.
///
/// zbus stops reading the whole connection, replies included, while one
/// stream's queue is full. A task of its own therefore empties the queue, also
/// while the waiter is busy reading.
pub(crate) struct Signals {
    seen: watch::Receiver<()>,
    reader: AbortHandle,
}

impl Signals {
    pub(crate) async fn subscribe(
        connection: &zbus::Connection,
        rule: zbus::MatchRule<'_>,
    ) -> zbus::Result<Self> {
        let mut stream = zbus::MessageStream::for_match_rule(rule, connection, None).await?;
        let (count, seen) = watch::channel(());
        let reader = runtime().spawn(async move {
            while let Some(Ok(_)) = stream.next().await {
                count.send_replace(());
            }
        });
        Ok(Self {
            seen,
            reader: reader.abort_handle(),
        })
    }

    /// Wait for a signal not waited for before, for at most `limit`, and answer
    /// whether one came. A subscription that ended cannot cut the wait short.
    pub(crate) async fn next(&mut self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        match tokio::time::timeout_at(deadline, self.seen.changed()).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                tokio::time::sleep_until(deadline).await;
                false
            }
            Err(_) => false,
        }
    }

    fn live(&self) -> bool {
        self.seen.has_changed().is_ok()
    }

    /// One pause between two reads of a fact, for at most `left`: until its
    /// signal, or [`MISSED_SIGNAL`]. Without a live subscription the pause is
    /// `unfed`.
    pub(crate) async fn pause(signals: &mut Option<Self>, unfed: Duration, left: Duration) {
        match signals.as_mut().filter(|signals| signals.live()) {
            Some(signals) => {
                signals.next(MISSED_SIGNAL.min(left)).await;
            }
            None => tokio::time::sleep(unfed.min(left)).await,
        }
    }

    /// [`Self::pause`], blocking.
    pub(crate) fn pause_blocking(signals: &mut Option<Self>, unfed: Duration, left: Duration) {
        let pause = async {
            Self::pause(signals, unfed, left).await;
            Ok(())
        };
        if run(pause).is_err() {
            std::thread::sleep(unfed.min(left));
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Changes of the owner of the well-known `name` on the session bus.
pub(crate) fn owner_changes(name: &'static str, budget: Duration) -> anyhow::Result<Signals> {
    run(async move {
        tokio::time::timeout(budget, async {
            owner_changes_on(&zbus::Connection::session().await?, name).await
        })
        .await
        .map_err(|_| anyhow::anyhow!("the session bus did not accept a watch of {name}"))?
    })
}

async fn owner_changes_on(connection: &zbus::Connection, name: &str) -> anyhow::Result<Signals> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .add_arg(name)?
        .build();
    Ok(Signals::subscribe(connection, rule).await?)
}

/// Held while the address is discovered and exported.
static ADOPT: Mutex<()> = Mutex::new(());

/// `comm` names (15-char-truncated by the kernel) of long-lived desktop-session
/// leaders that carry `DBUS_SESSION_BUS_ADDRESS` in their environment. Matched
/// by prefix in both directions so the truncation (`gnome-session-binary` →
/// `gnome-session-b`, `cinnamon-session` → `cinnamon-sessio`) still hits.
const SESSION_PROCESS_COMMS: &[&str] = &[
    "xfce4-session",
    "xfsettingsd",
    "xfwm4",
    "gnome-session-binary",
    "gnome-shell",
    "mate-session",
    "lxqt-session",
    "cinnamon-session",
    "plasma_session",
    "ksmserver",
    "plasmashell",
    "sway",
    "labwc",
    "dbus-daemon",
];

/// Discover and export `DBUS_SESSION_BUS_ADDRESS` when it is unset, so AT-SPI
/// works even when the daemon was started outside the desktop session
/// (container, headless, `runuser`, systemd system unit). Returns whether a
/// session bus address is set. Cheap once it is; until then each call looks
/// again (the desktop session may start after the daemon).
pub fn ensure_session_bus_discovered() -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        return true;
    }
    let _adopting = ADOPT.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        return true;
    }
    if let Some(address) = discover_session_bus_address() {
        // Set once, before this process's first session-bus connect.
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address);
        tracing::info!(
            target: "cua-driver",
            "DBUS_SESSION_BUS_ADDRESS was unset; adopted the desktop session bus at {address} \
             so AT-SPI works without a session-attached launch"
        );
        true
    } else {
        tracing::debug!(
            target: "cua-driver",
            "DBUS_SESSION_BUS_ADDRESS unset and no session bus found \
             (no /run/user/<uid>/bus socket, no desktop-session process exposing it); \
             AT-SPI trees may stay empty — start the daemon inside the desktop session"
        );
        false
    }
}

/// Prefer the standard systemd user-bus socket; fall back to reading the
/// address from a running desktop-session process's environment.
pub(crate) fn discover_session_bus_address() -> Option<String> {
    let uid = current_uid();
    let standard_socket = format!("/run/user/{uid}/bus");
    if std::path::Path::new(&standard_socket).exists() {
        return Some(format!("unix:path={standard_socket}"));
    }
    discover_from_session_process_environ()
}

/// The daemon's real uid, read from `/proc/self` (no libc dependency). Falls
/// back to 0 if `/proc` is unreadable — the standard-socket probe then just
/// misses and we go to the environ scan.
pub(crate) fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

/// Scan `/proc` for a desktop-session leader and return the
/// `DBUS_SESSION_BUS_ADDRESS` from its environment, if any. Only processes the
/// daemon's uid owns are readable; that is exactly the desktop user's session,
/// which is what we want.
fn discover_from_session_process_environ() -> Option<String> {
    let proc_dir = std::fs::read_dir("/proc").ok()?;
    for entry in proc_dir.flatten() {
        let pid_dir = entry.path();
        let comm = std::fs::read_to_string(pid_dir.join("comm")).unwrap_or_default();
        let comm = comm.trim();
        if comm.is_empty() || !is_session_process(comm) {
            continue;
        }
        // `environ` is NUL-separated KEY=VALUE; unreadable for other-uid procs.
        let environ = match std::fs::read(pid_dir.join("environ")) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if let Some(address) = dbus_address_from_environ(&environ) {
            return Some(address);
        }
    }
    None
}

/// Extract a non-empty `DBUS_SESSION_BUS_ADDRESS` from a NUL-separated
/// `/proc/<pid>/environ` blob. Split out so the parse is unit-tested without a
/// live process.
fn dbus_address_from_environ(environ: &[u8]) -> Option<String> {
    for kv in environ.split(|&b| b == 0) {
        if let Some(value) = kv.strip_prefix(b"DBUS_SESSION_BUS_ADDRESS=") {
            if let Ok(address) = std::str::from_utf8(value) {
                if !address.is_empty() {
                    return Some(address.to_owned());
                }
            }
        }
    }
    None
}

/// True when `comm` looks like a desktop-session leader, tolerating the
/// kernel's 15-char `comm` truncation in either direction. Empty `comm` never
/// matches (every string "starts with" the empty string, so it must be
/// excluded explicitly).
fn is_session_process(comm: &str) -> bool {
    if comm.is_empty() {
        return false;
    }
    SESSION_PROCESS_COMMS
        .iter()
        .any(|known| known.starts_with(comm) || comm.starts_with(known))
}

#[cfg(test)]
mod signal_tests {
    use super::*;
    use crate::atspi::native::input_dispatch_tests::{private_bus, PrivateBus};
    use tokio::time::Instant;

    const HOUR: Duration = Duration::from_secs(3600);
    const PATH: &str = "/org/cua/Test";

    /// An application and the driver on a private bus. `None` when dbus-daemon
    /// is missing.
    async fn pair() -> Option<(PrivateBus, zbus::Connection, zbus::Connection)> {
        let (bus, address) = private_bus()?;
        let open = || zbus::connection::Builder::address(address.as_str()).unwrap();
        let (app, driver) = tokio::join!(open().build(), open().build());
        Some((bus, app.unwrap(), driver.unwrap()))
    }

    fn at(path: &str) -> zbus::MatchRule<'_> {
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
        rule.path(path).unwrap().build()
    }

    async fn emit(app: &zbus::Connection, path: &str) {
        app.emit_signal(None::<&str>, path, "org.cua.Test", "Changed", &())
            .await
            .unwrap();
    }

    /// The bus delivers in order, so once a signal sent to `/last` arrives,
    /// `driver` has read all that `app` sent before it.
    async fn delivered(app: &zbus::Connection, last: &mut zbus::MessageStream) {
        emit(app, "/last").await;
        let arrived = tokio::time::timeout(Duration::from_secs(30), last.next()).await;
        arrived.expect("the connection reads").unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_signal_ends_the_wait_at_once_and_an_older_or_foreign_one_never_does() {
        let Some((_bus, app, driver)) = pair().await else {
            return;
        };
        let last = zbus::MessageStream::for_match_rule(at("/last"), &driver, None);
        let mut last = last.await.unwrap();
        emit(&app, PATH).await;
        // Emitting only writes to the app's connection. Let the bus process
        // the old signal before the driver installs its match on another one.
        delivered(&app, &mut last).await;
        let mut signals = Signals::subscribe(&driver, at(PATH)).await.unwrap();
        emit(&app, "/other").await;
        delivered(&app, &mut last).await;
        assert!(!signals.next(Duration::from_millis(30)).await);

        let started = Instant::now();
        let (noticed, ()) = tokio::join!(signals.next(HOUR), emit(&app, PATH));
        assert!(noticed && started.elapsed() < Duration::from_secs(30));
        // It was waited for, so it wakes no later wait.
        assert!(!signals.next(Duration::from_millis(30)).await);
    }

    /// More signals than a zbus queue holds arrive while nobody waits. The
    /// connection must still read, and the burst is one reason to look again.
    #[tokio::test]
    async fn an_unread_burst_neither_stalls_the_connection_nor_repeats() {
        let Some((_bus, app, driver)) = pair().await else {
            return;
        };
        let last = zbus::MessageStream::for_match_rule(at("/last"), &driver, None);
        let mut last = last.await.unwrap();
        let mut signals = Signals::subscribe(&driver, at(PATH)).await.unwrap();
        for _ in 0..500 {
            emit(&app, PATH).await;
        }
        delivered(&app, &mut last).await;
        // The reader may still be a few signals behind the connection.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(signals.next(HOUR).await);
        assert!(!signals.next(Duration::from_millis(30)).await);
        assert!(signals.live());
    }

    #[tokio::test]
    async fn a_lost_connection_keeps_the_pace_of_an_unwatched_wait() {
        let Some((bus, _app, driver)) = pair().await else {
            return;
        };
        let mut signals = Some(Signals::subscribe(&driver, at(PATH)).await.unwrap());
        drop(bus);
        while signals.as_ref().unwrap().live() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let limit = Duration::from_millis(30);
        for unwatched in [false, true] {
            if unwatched {
                signals = None;
            }
            let started = Instant::now();
            Signals::pause(&mut signals, limit, HOUR).await;
            assert!(started.elapsed() >= limit);
            let started = Instant::now();
            Signals::pause(&mut signals, HOUR, limit).await;
            assert!(started.elapsed() >= limit);
        }
    }

    /// The wait for a service that another process is about to start.
    #[test]
    fn a_name_that_gains_an_owner_ends_the_wait() {
        runtime().block_on(async {
            let Some((_bus, service, driver)) = pair().await else {
                return;
            };
            let name = "org.cua.Test";
            let mut changes = owner_changes_on(&driver, name).await.unwrap();
            service.request_name("org.cua.Other").await.unwrap();
            assert!(!changes.next(Duration::from_millis(30)).await);
            let started = Instant::now();
            let (noticed, owned) = tokio::join!(changes.next(HOUR), service.request_name(name));
            owned.unwrap();
            assert!(noticed && started.elapsed() < Duration::from_secs(30));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn one_shot_calls_borrow_the_host_scheduler() {
        let id = Handle::current().id();
        tokio::spawn(async move {
            assert_eq!(
                run(async {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    Ok(Handle::current().id())
                })
                .unwrap(),
                id
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_single_threaded_host_can_call_the_bus_without_nesting_runtimes() {
        let host = Handle::current().id();
        assert_ne!(run(async { Ok(Handle::current().id()) }).unwrap(), host);
    }

    #[test]
    fn matches_session_leaders_with_comm_truncation() {
        // Full names.
        assert!(is_session_process("xfce4-session"));
        assert!(is_session_process("sway"));
        // Kernel-truncated comm (15 chars).
        assert!(is_session_process("gnome-session-b")); // gnome-session-binary
        assert!(is_session_process("cinnamon-sessio")); // cinnamon-session
                                                        // Non-session processes are ignored.
        assert!(!is_session_process("bash"));
        assert!(!is_session_process("cua-driver"));
        assert!(!is_session_process(""));
    }

    #[test]
    fn parses_dbus_address_from_environ_blob() {
        // Realistic NUL-separated /proc/<pid>/environ.
        let environ = b"PATH=/usr/bin\0DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\0HOME=/home/cua\0";
        assert_eq!(
            dbus_address_from_environ(environ).as_deref(),
            Some("unix:path=/run/user/1000/bus")
        );
        // Not anchored to the first entry, and tolerates a trailing NUL.
        let mid = b"A=1\0DBUS_SESSION_BUS_ADDRESS=unix:abstract=/tmp/dbus-xyz\0";
        assert_eq!(
            dbus_address_from_environ(mid).as_deref(),
            Some("unix:abstract=/tmp/dbus-xyz")
        );
    }

    #[test]
    fn dbus_address_absent_or_empty_is_none() {
        assert_eq!(dbus_address_from_environ(b"PATH=/usr/bin\0HOME=/x\0"), None);
        // Present but empty value must not match (avoids exporting "").
        assert_eq!(
            dbus_address_from_environ(b"DBUS_SESSION_BUS_ADDRESS=\0"),
            None
        );
        assert_eq!(dbus_address_from_environ(b""), None);
        // A key that merely contains the name as a substring must not match.
        assert_eq!(
            dbus_address_from_environ(b"OLD_DBUS_SESSION_BUS_ADDRESS=x\0"),
            None
        );
    }
}
