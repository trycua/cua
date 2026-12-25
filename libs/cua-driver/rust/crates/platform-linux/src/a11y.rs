// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Switch on Chromium / Electron accessibility for the whole desktop session.
//!
//! Chromium — and therefore every Electron, CEF, and Chrome-based app — ships
//! its accessibility tree disabled and only builds it once it believes an
//! assistive technology is listening. It decides that by watching the
//! freedesktop accessibility status published on the session bus: the
//! `org.a11y.Bus` service exposes an `org.a11y.Status` interface whose
//! `ScreenReaderEnabled` property is the signal. Until that property is true a
//! Chromium window registers either nothing or an empty application on the
//! AT-SPI registry, so [`crate::atspi`] walks an empty tree and
//! `get_window_state` reports the app as having no elements — it is invisible
//! to the driver. Electron apps shipped as AppImages behave identically; they
//! embed the same Chromium.
//!
//! A real screen reader turns the Chromium signal on. Doing that ourselves is
//! unsafe on GNOME and COSMIC: their session services treat the signal as a user
//! request and launch Orca. Those desktops therefore get only the generic
//! `IsEnabled` signal by default. A daemon whose environment names no desktop
//! (one started from a system unit) treats the session as GNOME when
//! `org.gnome.Shell` has an owner on the session bus. Cinnamon cannot safely
//! receive even that reduced signal: its settings daemon derives toolkit
//! accessibility from the screen-reader setting and can enter a high-frequency
//! settings write loop when they disagree. Cinnamon therefore receives no
//! advertisement by default.
//! Other desktops retain the Chromium signal for compatibility, and a caller
//! can choose either policy explicitly with `CUA_DRIVER_RS_A11Y_ADVERTISE_MODE`.
//!
//! The advertisement is a lease. The bus launcher (`at-spi-bus-launcher`)
//! mirrors every `org.a11y.Status` write into the user's gsettings keys
//! (`org.gnome.desktop.a11y.applications screen-reader-enabled` and
//! `org.gnome.desktop.interface toolkit-accessibility`) and reads them back at
//! the next login, so a flag the driver leaves on outlives the driver (#4894,
//! #7961). Each driver process therefore records, in a per-user ledger, which
//! flags it needs and which flags a driver turned on. When the last live driver
//! that needs a flag stops, the flag that a driver turned on is set back to
//! false, which also sets both gsettings keys back. A flag that was already on
//! when the driver started is never touched, and a flag is left on when a
//! screen reader is running at release time. A driver that died without
//! releasing (SIGKILL, crash) is pruned by the next driver that starts or stops.
//!
//! Everything here is best-effort. A session without an accessibility bus (some
//! headless or minimal setups) just yields an error we log and ignore; enabling
//! accessibility must never be able to fail daemon startup.

use std::collections::BTreeSet;
use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context};
use atspi::zbus;
use serde::{Deserialize, Serialize};

/// Well-known session-bus name of the freedesktop accessibility-bus launcher,
/// which also carries the session's accessibility status.
pub(crate) const ACCESSIBILITY_BUS_SERVICE: &str = "org.a11y.Bus";
/// Object on [`ACCESSIBILITY_BUS_SERVICE`] exposing `org.a11y.Status`.
const ACCESSIBILITY_BUS_OBJECT: &str = "/org/a11y/bus";
/// Interface holding the session's accessibility-enabled / screen-reader flags.
const ACCESSIBILITY_STATUS_INTERFACE: &str = "org.a11y.Status";
/// Bound on the session-bus question whether GNOME Shell is running.
const GNOME_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound on one round of status-bus work, so a wedged bus cannot hold
/// startup, shutdown, or the ledger lock indefinitely.
const STATUS_BUS_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on waiting for another driver's ledger transaction.
const LEDGER_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
/// Process names of screen readers that need the flags on. When one runs at
/// release time the driver leaves every flag on.
const SCREEN_READER_PROCESS_NAMES: &[&str] = &["orca", "odilia"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdvertiseMode {
    All,
    IsEnabledOnly,
    None,
}

/// One `org.a11y.Status` property. Ordered so `ScreenReaderEnabled` is
/// restored before `IsEnabled`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
enum StatusFlag {
    /// Property Chromium watches to decide whether to build its AT-SPI tree.
    ScreenReaderEnabled,
    /// Companion property GTK/Qt watch to load their AT-SPI bridges.
    IsEnabled,
}

impl StatusFlag {
    fn property(self) -> &'static str {
        match self {
            Self::ScreenReaderEnabled => "ScreenReaderEnabled",
            Self::IsEnabled => "IsEnabled",
        }
    }
}

impl AdvertiseMode {
    fn needed_flags(self) -> BTreeSet<StatusFlag> {
        match self {
            Self::All => [StatusFlag::ScreenReaderEnabled, StatusFlag::IsEnabled].into(),
            Self::IsEnabledOnly => [StatusFlag::IsEnabled].into(),
            Self::None => BTreeSet::new(),
        }
    }
}

/// Identity of one driver process, stable against pid reuse and reboots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProcessIdentity {
    pid: u32,
    /// Start time in clock ticks since boot (`/proc/<pid>/stat` field 22).
    start_ticks: u64,
    boot_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Holder {
    #[serde(flatten)]
    process: ProcessIdentity,
    needs: BTreeSet<StatusFlag>,
}

/// Per-user record shared by every driver process of the user.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct Ledger {
    /// Flags a driver turned on and that no driver has set back yet.
    #[serde(default)]
    owned: BTreeSet<StatusFlag>,
    /// Driver processes that advertise, with the flags each needs.
    #[serde(default)]
    holders: Vec<Holder>,
}

/// Read and write access to the session's `org.a11y.Status` flags.
trait StatusFlags {
    fn get(&mut self, flag: StatusFlag) -> anyhow::Result<bool>;
    fn set(&mut self, flag: StatusFlag, value: bool) -> anyhow::Result<()>;
}

/// What the ledger logic needs to know about the host's processes.
trait ProcessView {
    fn is_alive(&self, process: &ProcessIdentity) -> bool;
    fn screen_reader_running(&self) -> bool;
}

impl Ledger {
    /// Register `holder`, turn on each flag it needs that is off, and restore
    /// owned flags nobody needs any more (for example one left by a driver that
    /// was killed).
    fn acquire(
        &mut self,
        holder: Holder,
        bus: &mut dyn StatusFlags,
        processes: &dyn ProcessView,
    ) -> anyhow::Result<()> {
        self.holders
            .retain(|existing| existing.process != holder.process);
        let needs = holder.needs.clone();
        self.holders.push(holder);
        let mut first_error = None;
        // Read every flag before writing one: at-spi-bus-launcher turns
        // `IsEnabled` on together with `ScreenReaderEnabled`, and a read after
        // that write would take the driver's own change for someone else's.
        let current: Vec<_> = needs
            .into_iter()
            .map(|flag| (flag, bus.get(flag)))
            .collect();
        for (flag, value) in current {
            // Don't clobber a screen reader the user is already running: only
            // write when a flag is currently false, so an active Orca session
            // stays authoritative and is never recorded as ours.
            let result = match value {
                Ok(true) => Ok(()),
                Ok(false) => bus.set(flag, true).map(|()| {
                    self.owned.insert(flag);
                }),
                // An unreadable flag may be on for someone else; never claim it.
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                // `ScreenReaderEnabled` is only a convenience for toolkits that
                // wait on it: at-spi2-core 2.62 no longer has the property, and
                // a missing or unwritable flag there must not fail the
                // advertisement or keep `IsEnabled` from being set (#9617).
                if flag == StatusFlag::ScreenReaderEnabled {
                    tracing::debug!(
                        %error,
                        "ScreenReaderEnabled is not writable here; setting IsEnabled only"
                    );
                } else {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Err(error) = self.reconcile(bus, processes) {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Drop `process` from the holders and restore owned flags nobody needs.
    fn release(
        &mut self,
        process: &ProcessIdentity,
        bus: &mut dyn StatusFlags,
        processes: &dyn ProcessView,
    ) -> anyhow::Result<()> {
        self.holders.retain(|holder| &holder.process != process);
        self.reconcile(bus, processes)
    }

    /// Prune dead holders, then set each owned flag that no live holder needs
    /// back to false. A flag stays owned when the bus cannot be read or
    /// written, so a later start or stop retries it.
    fn reconcile(
        &mut self,
        bus: &mut dyn StatusFlags,
        processes: &dyn ProcessView,
    ) -> anyhow::Result<()> {
        self.holders
            .retain(|holder| processes.is_alive(&holder.process));
        let needed: BTreeSet<StatusFlag> = self
            .holders
            .iter()
            .flat_map(|holder| holder.needs.iter().copied())
            .collect();
        let unneeded: Vec<StatusFlag> = self.owned.difference(&needed).copied().collect();
        if unneeded.is_empty() {
            return Ok(());
        }
        if processes.screen_reader_running() {
            // A screen reader needs the flags now. Hand them over rather than
            // turning them off under it.
            for flag in unneeded {
                self.owned.remove(&flag);
            }
            return Ok(());
        }
        let mut first_error = None;
        for flag in unneeded {
            let result = match bus.get(flag) {
                Ok(true) => bus.set(flag, false),
                // Someone else already turned it off.
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    self.owned.remove(&flag);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Holds this process's accessibility advertisement. Dropping the last lease
/// in the process releases it: each flag a driver turned on goes back to false
/// once no other live driver needs it.
#[must_use = "dropping the lease releases the accessibility advertisement"]
pub struct AccessibilityAdvertisement {
    _private: (),
}

impl Drop for AccessibilityAdvertisement {
    fn drop(&mut self) {
        let mut state = process_state().lock().unwrap_or_else(|e| e.into_inner());
        state.leases = state.leases.saturating_sub(1);
        if state.leases > 0 {
            return;
        }
        let Some(registered) = state.registered.take() else {
            return;
        };
        // Keep `state` locked so a lease taken meanwhile in this process
        // registers after this release, not before it.
        if let Err(error) =
            with_ledger(|ledger, bus, processes| ledger.release(&registered, bus, processes))
        {
            tracing::debug!("could not restore the session accessibility flags: {error:#}");
        }
    }
}

struct ProcessState {
    leases: usize,
    /// This process's ledger identity while it is registered as a holder.
    registered: Option<ProcessIdentity>,
}

fn process_state() -> &'static Mutex<ProcessState> {
    static STATE: Mutex<ProcessState> = Mutex::new(ProcessState {
        leases: 0,
        registered: None,
    });
    &STATE
}

/// The session's desktop: the one its environment names, else GNOME when GNOME
/// Shell owns its bus name, for a daemon started from a system unit whose
/// environment names no desktop.
fn desktop_name(env: Option<String>, gnome_shell: impl FnOnce() -> bool) -> Option<String> {
    env.or_else(|| gnome_shell().then(|| "GNOME".to_owned()))
}

/// Whether GNOME Shell runs in this session. A bus that cannot say counts as no.
fn gnome_shell_on_session_bus() -> bool {
    crate::session_bus::has_owner("org.gnome.Shell", GNOME_SHELL_PROBE_TIMEOUT).unwrap_or(false)
}

/// Advertise an assistive technology to the session, so Chromium/Electron
/// (including Electron AppImages), GTK, and Qt expose their accessibility
/// trees to [`crate::atspi`]. Returns a lease to hold for as long as the
/// driver runs; leases in one process share one advertisement. Best-effort:
/// any failure is logged and swallowed so it can never block startup.
pub fn advertise_accessibility() -> Option<AccessibilityAdvertisement> {
    let mode = advertise_mode_from(
        std::env::var_os("CUA_DRIVER_RS_DISABLE_A11Y_ADVERTISE").is_some(),
        std::env::var("CUA_DRIVER_RS_A11Y_ADVERTISE_MODE")
            .ok()
            .as_deref(),
        || {
            desktop_name(
                std::env::var("XDG_CURRENT_DESKTOP")
                    .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
                    .or_else(|_| std::env::var("DESKTOP_SESSION"))
                    .ok(),
                gnome_shell_on_session_bus,
            )
        },
    );
    let mut state = process_state().lock().unwrap_or_else(|e| e.into_inner());
    if mode == AdvertiseMode::None {
        tracing::debug!("accessibility advertisement disabled; not advertising");
        // Still restore flags a killed driver left on that no live driver
        // needs. Without a ledger there is nothing to restore, so leave the
        // bus and the state directory alone.
        if state.leases == 0 && ledger_path().is_some_and(|path| path.exists()) {
            let _ = with_ledger(|ledger, bus, processes| ledger.reconcile(bus, processes));
        }
        return None;
    }
    state.leases += 1;
    if state.leases == 1 {
        match current_process_identity() {
            Ok(process) => {
                let holder = Holder {
                    process: process.clone(),
                    needs: mode.needed_flags(),
                };
                if let Err(error) =
                    with_ledger(|ledger, bus, processes| ledger.acquire(holder, bus, processes))
                {
                    tracing::debug!(
                        "skipped advertising accessibility to the session \
                         (Chromium/Electron trees may stay empty): {error:#}"
                    );
                }
                // Registered even after a partial failure, so release prunes
                // the holder and restores whatever was turned on.
                state.registered = Some(process);
            }
            Err(error) => {
                tracing::debug!("skipped advertising accessibility to the session: {error:#}")
            }
        }
    }
    Some(AccessibilityAdvertisement { _private: () })
}

/// Run one ledger transaction under the per-user ledger lock, against the
/// live session bus and process table. Without a usable ledger file the
/// transaction runs on an empty, unrecorded ledger: the driver still
/// advertises, but cannot restore what it changed.
fn with_ledger(
    transaction: impl FnOnce(&mut Ledger, &mut dyn StatusFlags, &dyn ProcessView) -> anyhow::Result<()>
        + Send,
) -> anyhow::Result<()> {
    let mut file = match ledger_path()
        .context("no per-user state directory")
        .and_then(|path| LockedLedgerFile::open(&path))
    {
        Ok(file) => Some(file),
        Err(error) => {
            tracing::debug!(
                "accessibility ledger unavailable; flags the driver turns on \
                 will not be restored: {error:#}"
            );
            None
        }
    };
    let mut ledger = file
        .as_mut()
        .map(LockedLedgerFile::read)
        .unwrap_or_default();
    let before = ledger.clone();
    let (ledger, outcome) = on_bus_thread(move |bus| {
        let outcome = transaction(&mut ledger, bus, &HostProcesses);
        (ledger, outcome)
    })?;
    if let Some(file) = file.as_mut().filter(|_| ledger != before) {
        file.write(&ledger)?;
    }
    outcome
}

fn ledger_path() -> Option<PathBuf> {
    // Persistent rather than in $XDG_RUNTIME_DIR: the gsettings keys survive a
    // logout, so ownership of a flag left on by a killed driver must too.
    Some(
        dirs::state_dir()?
            .join("cua-driver")
            .join("a11y-advertisement.json"),
    )
}

/// The ledger file, held under an exclusive `flock` for its lifetime.
struct LockedLedgerFile {
    file: std::fs::File,
}

impl LockedLedgerFile {
    fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        // Bounded, so a driver stopped while holding the lock (SIGSTOP)
        // cannot hang every other driver's startup or shutdown.
        let deadline = std::time::Instant::now() + LEDGER_LOCK_TIMEOUT;
        loop {
            // SAFETY: `file` owns a valid descriptor for the duration of the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { file });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(error).with_context(|| format!("locking {}", path.display()));
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("timed out waiting for the lock on {}", path.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The recorded ledger. An empty or unreadable file is an empty ledger.
    fn read(&mut self) -> Ledger {
        let mut text = String::new();
        if self.file.rewind().is_err() || self.file.read_to_string(&mut text).is_err() {
            return Ledger::default();
        }
        if text.trim().is_empty() {
            return Ledger::default();
        }
        serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!("ignoring an unreadable accessibility ledger: {error}");
            Ledger::default()
        })
    }

    fn write(&mut self, ledger: &Ledger) -> anyhow::Result<()> {
        let text = serde_json::to_vec(ledger)?;
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(&text)?;
        // Only a claim must survive a power loss; losing its removal just makes
        // the next driver check the flag again.
        if !ledger.owned.is_empty() {
            self.file.sync_data()?;
        }
        Ok(())
    }
}

/// Run `work` against the session's `org.a11y.Status` on a dedicated thread.
///
/// The daemon's tokio runtime may already drive the calling thread, and
/// `block_on` panics inside a runtime, so the bus work runs on its own OS
/// thread with a small runtime of its own, then joins.
fn on_bus_thread<T: Send>(
    work: impl FnOnce(&mut dyn StatusFlags) -> T + Send,
) -> anyhow::Result<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("cua-a11y-advertise".into())
            .spawn_scoped(scope, move || -> anyhow::Result<T> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                // Connects on first use, so a transaction with nothing to change
                // never waits on a stalled session bus.
                let mut bus = SessionStatusBus {
                    runtime: &runtime,
                    status: None,
                };
                Ok(work(&mut bus))
            })
            .context("spawning the accessibility-advertise thread")?
            .join()
            .map_err(|_| anyhow!("accessibility-advertise thread panicked"))?
    })
}

struct SessionStatusBus<'runtime> {
    runtime: &'runtime tokio::runtime::Runtime,
    /// The connection, or why it failed: one failed connect is not retried in
    /// the same transaction, so a stalled bus costs one timeout, not one per
    /// flag.
    status: Option<Result<zbus::Proxy<'static>, String>>,
}

impl SessionStatusBus<'_> {
    fn status(&mut self) -> anyhow::Result<zbus::Proxy<'static>> {
        match &self.status {
            Some(Ok(status)) => return Ok(status.clone()),
            Some(Err(error)) => return Err(anyhow!("{error}")),
            None => {}
        }
        // `timeout` needs the runtime's timer, so it is built inside `block_on`.
        let status = self
            .runtime
            .block_on(async {
                tokio::time::timeout(STATUS_BUS_TIMEOUT, async {
                    let session_bus = zbus::Connection::session().await?;
                    anyhow::Ok(
                        zbus::Proxy::new(
                            &session_bus,
                            ACCESSIBILITY_BUS_SERVICE,
                            ACCESSIBILITY_BUS_OBJECT,
                            ACCESSIBILITY_STATUS_INTERFACE,
                        )
                        .await?,
                    )
                })
                .await
            })
            .context("timed out connecting to the session bus")
            .and_then(|connected| connected);
        self.status = Some(
            status
                .as_ref()
                .cloned()
                .map_err(|error| format!("{error:#}")),
        );
        status
    }
}

impl StatusFlags for SessionStatusBus<'_> {
    fn get(&mut self, flag: StatusFlag) -> anyhow::Result<bool> {
        let status = self.status()?;
        self.runtime.block_on(async {
            tokio::time::timeout(
                STATUS_BUS_TIMEOUT,
                status.get_property::<bool>(flag.property()),
            )
            .await
            .with_context(|| format!("timed out reading {}", flag.property()))?
            .with_context(|| format!("reading {}", flag.property()))
        })
    }

    fn set(&mut self, flag: StatusFlag, value: bool) -> anyhow::Result<()> {
        let status = self.status()?;
        self.runtime.block_on(async {
            tokio::time::timeout(
                STATUS_BUS_TIMEOUT,
                status.set_property(flag.property(), value),
            )
            .await
            .with_context(|| format!("timed out writing {}", flag.property()))?
            .with_context(|| format!("writing {}", flag.property()))
        })
    }
}

struct HostProcesses;

impl ProcessView for HostProcesses {
    fn is_alive(&self, process: &ProcessIdentity) -> bool {
        read_boot_id().is_some_and(|boot_id| boot_id == process.boot_id)
            && read_start_ticks(process.pid).is_some_and(|ticks| ticks == process.start_ticks)
    }

    fn screen_reader_running(&self) -> bool {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.bytes().all(|byte| byte.is_ascii_digit())
                    && std::fs::read_to_string(entry.path().join("comm"))
                        .is_ok_and(|comm| is_screen_reader_process_name(comm.trim()))
            })
        })
    }
}

fn is_screen_reader_process_name(name: &str) -> bool {
    SCREEN_READER_PROCESS_NAMES.contains(&name)
}

fn current_process_identity() -> anyhow::Result<ProcessIdentity> {
    let pid = std::process::id();
    Ok(ProcessIdentity {
        pid,
        start_ticks: read_start_ticks(pid).context("reading this process's start time")?,
        boot_id: read_boot_id().context("reading the boot id")?,
    })
}

fn read_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
}

fn read_start_ticks(pid: u32) -> Option<u64> {
    parse_start_ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Field 22 (`starttime`) of `/proc/<pid>/stat`. The command name in field 2
/// may contain spaces and parentheses, so fields are counted after its last
/// closing parenthesis. `None` for a process that has exited but that its
/// parent has not reaped (state `Z` or `X`).
fn parse_start_ticks(stat: &str) -> Option<u64> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

fn advertise_mode_from<D: AsRef<str>>(
    disabled: bool,
    configured: Option<&str>,
    desktop: impl FnOnce() -> Option<D>,
) -> AdvertiseMode {
    if disabled {
        return AdvertiseMode::None;
    }
    match configured
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("all") => AdvertiseMode::All,
        Some("is_enabled_only") => AdvertiseMode::IsEnabledOnly,
        Some("none") => AdvertiseMode::None,
        Some(other) => {
            tracing::warn!(
                mode = other,
                "unknown CUA_DRIVER_RS_A11Y_ADVERTISE_MODE; using desktop default"
            );
            desktop_default_mode(desktop().as_ref().map(AsRef::as_ref))
        }
        None => desktop_default_mode(desktop().as_ref().map(AsRef::as_ref)),
    }
}

fn desktop_default_mode(desktop: Option<&str>) -> AdvertiseMode {
    let has_desktop = |candidate: &str| {
        desktop.is_some_and(|desktop| {
            desktop
                .split([':', ';'])
                .map(str::trim)
                .any(|part| part.eq_ignore_ascii_case(candidate))
        })
    };

    // Cinnamon mirrors its GNOME and Cinnamon accessibility schemas and
    // recomputes toolkit accessibility from the assistive-technology toggles.
    // Advertising only IsEnabled can therefore livelock the settings daemons,
    // while advertising ScreenReaderEnabled launches Orca. Fail closed.
    if has_desktop("cinnamon") || has_desktop("x-cinnamon") {
        AdvertiseMode::None
    } else if has_desktop("gnome") || has_desktop("cosmic") {
        AdvertiseMode::IsEnabledOnly
    } else {
        AdvertiseMode::All
    }
}

#[cfg(test)]
mod tests {
    use super::{
        advertise_mode_from, desktop_name, parse_start_ticks, AdvertiseMode, Holder, Ledger,
        LockedLedgerFile, ProcessIdentity, ProcessView, SessionStatusBus, StatusFlag, StatusFlags,
        ACCESSIBILITY_BUS_OBJECT, ACCESSIBILITY_BUS_SERVICE, ACCESSIBILITY_STATUS_INTERFACE,
    };
    use std::collections::{BTreeMap, BTreeSet};

    use StatusFlag::{IsEnabled, ScreenReaderEnabled};

    #[test]
    fn a_session_with_no_desktop_variables_but_gnome_shell_counts_as_gnome() {
        let desktop = desktop_name(None, || true);
        assert_eq!(desktop.as_deref(), Some("GNOME"));
        assert_eq!(
            advertise_mode_from(false, None, || desktop.as_deref()),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(desktop_name(None, || false), None);
        assert_eq!(
            desktop_name(Some("XFCE".to_owned()), || panic!(
                "the bus is asked only without a desktop variable"
            )),
            Some("XFCE".to_owned())
        );
    }

    /// `org.a11y.Status` with the write log, as the bus launcher would see it.
    #[derive(Default)]
    struct FakeBus {
        flags: BTreeMap<StatusFlag, bool>,
        writes: Vec<(StatusFlag, bool)>,
        unreachable: bool,
    }

    impl FakeBus {
        fn with(flags: &[(StatusFlag, bool)]) -> Self {
            Self {
                flags: flags.iter().copied().collect(),
                ..Self::default()
            }
        }

        fn flag(&self, flag: StatusFlag) -> bool {
            self.flags.get(&flag).copied().unwrap_or(false)
        }
    }

    impl StatusFlags for FakeBus {
        fn get(&mut self, flag: StatusFlag) -> anyhow::Result<bool> {
            anyhow::ensure!(!self.unreachable, "bus unreachable");
            Ok(self.flag(flag))
        }

        fn set(&mut self, flag: StatusFlag, value: bool) -> anyhow::Result<()> {
            anyhow::ensure!(!self.unreachable, "bus unreachable");
            self.flags.insert(flag, value);
            // at-spi-bus-launcher turns `IsEnabled` on with a screen reader.
            if flag == ScreenReaderEnabled && value {
                self.flags.insert(IsEnabled, true);
            }
            self.writes.push((flag, value));
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeProcesses {
        dead: Vec<u32>,
        screen_reader: bool,
    }

    impl ProcessView for FakeProcesses {
        fn is_alive(&self, process: &ProcessIdentity) -> bool {
            !self.dead.contains(&process.pid)
        }

        fn screen_reader_running(&self) -> bool {
            self.screen_reader
        }
    }

    fn process(pid: u32) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            start_ticks: u64::from(pid) * 10,
            boot_id: "boot".into(),
        }
    }

    fn holder(pid: u32, mode: AdvertiseMode) -> Holder {
        Holder {
            process: process(pid),
            needs: mode.needed_flags(),
        }
    }

    fn all_off() -> FakeBus {
        FakeBus::with(&[(ScreenReaderEnabled, false), (IsEnabled, false)])
    }

    #[test]
    fn clean_stop_restores_every_flag_the_driver_turned_on() {
        for mode in [AdvertiseMode::All, AdvertiseMode::IsEnabledOnly] {
            let (mut ledger, mut bus, live) =
                (Ledger::default(), all_off(), FakeProcesses::default());
            ledger.acquire(holder(1, mode), &mut bus, &live).unwrap();
            assert!(bus.flag(IsEnabled), "mode={mode:?}");
            assert_eq!(bus.flag(ScreenReaderEnabled), mode == AdvertiseMode::All);

            ledger.release(&process(1), &mut bus, &live).unwrap();
            assert!(!bus.flag(IsEnabled), "mode={mode:?}");
            assert!(!bus.flag(ScreenReaderEnabled), "mode={mode:?}");
            assert_eq!(ledger, Ledger::default(), "mode={mode:?}");
        }
    }

    #[test]
    fn flags_on_before_the_driver_started_stay_on() {
        let mut ledger = Ledger::default();
        let mut bus = FakeBus::with(&[(ScreenReaderEnabled, true), (IsEnabled, true)]);
        let live = FakeProcesses::default();
        ledger
            .acquire(holder(1, AdvertiseMode::All), &mut bus, &live)
            .unwrap();
        ledger.release(&process(1), &mut bus, &live).unwrap();
        assert!(bus.writes.is_empty(), "{:?}", bus.writes);
    }

    #[test]
    fn only_the_last_driver_that_needs_a_flag_restores_it() {
        let (mut ledger, mut bus, live) = (Ledger::default(), all_off(), FakeProcesses::default());
        ledger
            .acquire(holder(1, AdvertiseMode::All), &mut bus, &live)
            .unwrap();
        ledger
            .acquire(holder(2, AdvertiseMode::IsEnabledOnly), &mut bus, &live)
            .unwrap();

        // The first driver stops: only the screen-reader flag lost its user.
        ledger.release(&process(1), &mut bus, &live).unwrap();
        assert!(!bus.flag(ScreenReaderEnabled));
        assert!(bus.flag(IsEnabled));

        ledger.release(&process(2), &mut bus, &live).unwrap();
        assert!(!bus.flag(IsEnabled));
    }

    #[test]
    fn a_driver_that_finds_a_flag_on_does_not_take_it_from_its_owner() {
        let (mut ledger, mut bus, live) = (Ledger::default(), all_off(), FakeProcesses::default());
        ledger
            .acquire(holder(1, AdvertiseMode::All), &mut bus, &live)
            .unwrap();
        ledger
            .acquire(holder(2, AdvertiseMode::All), &mut bus, &live)
            .unwrap();
        ledger.release(&process(2), &mut bus, &live).unwrap();
        assert!(bus.flag(ScreenReaderEnabled) && bus.flag(IsEnabled));
        ledger.release(&process(1), &mut bus, &live).unwrap();
        assert!(!bus.flag(ScreenReaderEnabled) && !bus.flag(IsEnabled));
    }

    #[test]
    fn a_running_screen_reader_keeps_the_flags_on() {
        let (mut ledger, mut bus) = (Ledger::default(), all_off());
        ledger
            .acquire(
                holder(1, AdvertiseMode::All),
                &mut bus,
                &FakeProcesses::default(),
            )
            .unwrap();
        let orca = FakeProcesses {
            screen_reader: true,
            ..FakeProcesses::default()
        };
        ledger.release(&process(1), &mut bus, &orca).unwrap();
        assert!(bus.flag(ScreenReaderEnabled) && bus.flag(IsEnabled));
        // Ownership passes to the screen reader; a later driver never turns
        // the flags off after it.
        assert_eq!(ledger, Ledger::default());
    }

    #[test]
    fn a_flag_turned_off_elsewhere_is_not_written_again() {
        let (mut ledger, mut bus, live) = (Ledger::default(), all_off(), FakeProcesses::default());
        ledger
            .acquire(holder(1, AdvertiseMode::IsEnabledOnly), &mut bus, &live)
            .unwrap();
        bus.flags.insert(IsEnabled, false);
        bus.writes.clear();
        ledger.release(&process(1), &mut bus, &live).unwrap();
        assert!(bus.writes.is_empty(), "{:?}", bus.writes);
        assert!(ledger.owned.is_empty());
    }

    #[test]
    fn the_next_driver_restores_flags_a_killed_driver_left_on() {
        let (mut ledger, mut bus) = (Ledger::default(), all_off());
        ledger
            .acquire(
                holder(1, AdvertiseMode::All),
                &mut bus,
                &FakeProcesses::default(),
            )
            .unwrap();
        // Driver 1 is killed. Driver 2 needs only IsEnabled.
        let after_kill = FakeProcesses {
            dead: vec![1],
            ..FakeProcesses::default()
        };
        ledger
            .acquire(
                holder(2, AdvertiseMode::IsEnabledOnly),
                &mut bus,
                &after_kill,
            )
            .unwrap();
        assert!(
            !bus.flag(ScreenReaderEnabled),
            "stale flag restored at start"
        );
        assert!(bus.flag(IsEnabled));
        // Driver 2 inherited the stale IsEnabled and restores it on stop.
        ledger.release(&process(2), &mut bus, &after_kill).unwrap();
        assert!(!bus.flag(IsEnabled));
        assert_eq!(ledger, Ledger::default());
    }

    #[test]
    fn a_non_advertising_driver_still_cleans_up_after_a_killed_one() {
        let (mut ledger, mut bus) = (Ledger::default(), all_off());
        ledger
            .acquire(
                holder(1, AdvertiseMode::All),
                &mut bus,
                &FakeProcesses::default(),
            )
            .unwrap();
        let after_kill = FakeProcesses {
            dead: vec![1],
            ..FakeProcesses::default()
        };
        ledger.reconcile(&mut bus, &after_kill).unwrap();
        assert!(!bus.flag(ScreenReaderEnabled) && !bus.flag(IsEnabled));
    }

    #[test]
    fn an_unreachable_bus_keeps_ownership_for_a_later_retry() {
        let (mut ledger, mut bus, live) = (Ledger::default(), all_off(), FakeProcesses::default());
        ledger
            .acquire(holder(1, AdvertiseMode::IsEnabledOnly), &mut bus, &live)
            .unwrap();
        bus.unreachable = true;
        assert!(ledger.release(&process(1), &mut bus, &live).is_err());
        assert_eq!(ledger.owned, BTreeSet::from([IsEnabled]));
        bus.unreachable = false;
        ledger.reconcile(&mut bus, &live).unwrap();
        assert!(!bus.flag(IsEnabled));
    }

    #[test]
    fn an_unreadable_flag_is_neither_written_nor_claimed() {
        let (mut ledger, live) = (Ledger::default(), FakeProcesses::default());
        let mut bus = FakeBus {
            unreachable: true,
            ..all_off()
        };
        assert!(ledger
            .acquire(holder(1, AdvertiseMode::All), &mut bus, &live)
            .is_err());
        assert!(bus.writes.is_empty(), "{:?}", bus.writes);
        assert!(ledger.owned.is_empty());
    }

    #[test]
    fn ledger_file_round_trips_and_treats_garbage_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("ledger.json");
        let ledger = Ledger {
            owned: BTreeSet::from([ScreenReaderEnabled]),
            holders: vec![holder(7, AdvertiseMode::All)],
        };
        {
            let mut file = LockedLedgerFile::open(&path).unwrap();
            assert_eq!(file.read(), Ledger::default());
            file.write(&ledger).unwrap();
        }
        assert_eq!(LockedLedgerFile::open(&path).unwrap().read(), ledger);
        {
            let mut file = LockedLedgerFile::open(&path).unwrap();
            file.write(&Ledger::default()).unwrap();
            assert_eq!(file.read(), Ledger::default(), "shorter write truncates");
        }
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            LockedLedgerFile::open(&path).unwrap().read(),
            Ledger::default()
        );
    }

    #[test]
    fn start_ticks_are_read_after_a_command_name_with_spaces_and_parens() {
        let stat =
            "4242 (a b) c)) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 10";
        assert_eq!(parse_start_ticks(stat), Some(987_654));
        assert_eq!(parse_start_ticks("4242 (short) S 1"), None);
    }

    #[test]
    fn a_killed_process_its_parent_has_not_reaped_reads_as_dead() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let process = ProcessIdentity {
            pid: child.id(),
            start_ticks: super::read_start_ticks(child.id()).unwrap(),
            boot_id: super::read_boot_id().unwrap(),
        };
        assert!(super::HostProcesses.is_alive(&process));
        child.kill().unwrap();
        // WNOWAIT returns once the child is a zombie and leaves it one.
        // SAFETY: `info` is a valid out pointer for the duration of the call.
        let waited = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let alive = super::HostProcesses.is_alive(&process);
        child.wait().unwrap();
        assert_eq!(waited, 0);
        assert!(!alive);
    }

    #[test]
    fn this_process_reads_as_alive_and_a_changed_start_time_as_dead() {
        let me = super::current_process_identity().unwrap();
        assert!(super::HostProcesses.is_alive(&me));
        let reused = ProcessIdentity {
            start_ticks: me.start_ticks + 1,
            ..me.clone()
        };
        assert!(!super::HostProcesses.is_alive(&reused));
        let other_boot = ProcessIdentity {
            boot_id: "another-boot".into(),
            ..me
        };
        assert!(!super::HostProcesses.is_alive(&other_boot));
    }

    #[test]
    fn known_screen_readers_are_recognized_by_process_name() {
        assert!(super::is_screen_reader_process_name("orca"));
        assert!(!super::is_screen_reader_process_name("cua-driver"));
    }

    #[test]
    fn gnome_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("ubuntu:GNOME")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cosmic_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, None, || Some("pop:COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cinnamon_default_leaves_accessibility_status_untouched() {
        for desktop in ["Cinnamon", "X-Cinnamon", "LinuxMint:X-Cinnamon"] {
            assert_eq!(
                advertise_mode_from(false, None, || Some(desktop)),
                AdvertiseMode::None,
                "desktop={desktop}"
            );
        }
    }

    #[test]
    fn cinnamon_safety_wins_in_composite_desktop_names() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("GNOME:X-Cinnamon")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn non_gnome_default_preserves_chromium_compatibility() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("KDE")),
            AdvertiseMode::All
        );
    }

    #[test]
    fn explicit_mode_overrides_desktop_default() {
        assert_eq!(
            advertise_mode_from(false, Some("all"), || Some("GNOME")),
            AdvertiseMode::All
        );
        assert_eq!(
            advertise_mode_from(false, Some("is_enabled_only"), || Some("KDE")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, Some("none"), || Some("KDE")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn legacy_disable_wins_over_explicit_mode() {
        assert_eq!(
            advertise_mode_from(true, Some("all"), || Some("KDE")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn a_disabled_or_explicit_mode_never_asks_for_the_desktop() {
        let unasked = || -> Option<&str> { panic!("the desktop is asked only for the default") };
        assert_eq!(
            advertise_mode_from(true, None, unasked),
            AdvertiseMode::None
        );
        assert_eq!(
            advertise_mode_from(false, Some("none"), unasked),
            AdvertiseMode::None
        );
        assert_eq!(
            advertise_mode_from(false, Some("all"), unasked),
            AdvertiseMode::All
        );
    }

    /// A session bus of its own, so the test touches nothing of the host's. `None` when `dbus-daemon` is not installed.
    struct PrivateBus {
        child: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl PrivateBus {
        fn start() -> Option<Self> {
            use std::io::BufRead as _;
            // Explicit config: a sandbox (Nix) has no session.conf, and then
            // `dbus-daemon --session` exits without printing an address.
            let dir = tempfile::tempdir().ok()?;
            let config = dir.path().join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type>\
                     <listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                     <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                     <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.path().display()
                ),
            )
            .ok()?;
            let mut child = match std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(error) => panic!("private test bus: {error}"),
            };
            let mut address = String::new();
            std::io::BufReader::new(child.stdout.take()?)
                .read_line(&mut address)
                .ok()?;
            let address = address.trim().to_owned();
            assert!(!address.is_empty(), "dbus-daemon printed no address");
            Some(Self {
                child,
                address,
                _dir: dir,
            })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// `org.a11y.Status` as at-spi2-core 2.62 has it: `IsEnabled` and nothing else.
    struct StatusWithoutScreenReader {
        is_enabled: bool,
    }

    #[zbus::interface(name = "org.a11y.Status")]
    impl StatusWithoutScreenReader {
        #[zbus(property)]
        fn is_enabled(&self) -> bool {
            self.is_enabled
        }

        #[zbus(property)]
        fn set_is_enabled(&mut self, value: bool) {
            self.is_enabled = value;
        }
    }

    #[test]
    fn is_enabled_is_still_set_when_the_status_has_no_screen_reader_property() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (service, proxy) = runtime.block_on(async {
            let service = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .name("org.a11y.Bus")
                .unwrap()
                .serve_at(
                    "/org/a11y/bus",
                    StatusWithoutScreenReader { is_enabled: false },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let proxy = super::zbus::Proxy::new(
                &client,
                ACCESSIBILITY_BUS_SERVICE,
                ACCESSIBILITY_BUS_OBJECT,
                ACCESSIBILITY_STATUS_INTERFACE,
            )
            .await
            .unwrap();
            (service, proxy)
        });
        let mut status_bus = SessionStatusBus {
            runtime: &runtime,
            status: Some(Ok(proxy)),
        };
        let mut ledger = Ledger::default();
        // The default mode on KDE: it asks for ScreenReaderEnabled first.
        ledger
            .acquire(
                holder(1, AdvertiseMode::All),
                &mut status_bus,
                &FakeProcesses::default(),
            )
            .expect("a missing ScreenReaderEnabled must not fail the advertisement");
        assert_eq!(ledger.owned, BTreeSet::from([IsEnabled]));
        runtime.block_on(async {
            let status = service
                .object_server()
                .interface::<_, StatusWithoutScreenReader>("/org/a11y/bus")
                .await
                .unwrap();
            assert!(status.get().await.is_enabled, "IsEnabled was not set");
        });
    }
}
