// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver doctor` — environment + install diagnostic probes.
//!
//! The doctor subcommand runs a battery of platform-aware probes and emits
//! a structured report (plain text by default, JSON via `--json`). Each probe
//! produces one line tagged `[ok]`, `[warn]`, or `[err]` so the output is
//! grep-friendly without losing detail.
//!
//! Exit code: `0` when every probe is `[ok]` or `[warn]`. Non-zero only when
//! at least one `[err]` probe failed — e.g. the binary cannot read its own
//! install dir. Warnings (e.g. running outside an interactive desktop on
//! Windows) do not fail because they are sometimes the expected state (CI
//! invocations of `doctor` to render the report).
//!
//! ## Probe categories
//!
//! - **Cross-platform**: version + arch, install layout, home dir, daemon,
//!   telemetry state, read-only browser readiness (existing-profile grant,
//!   detected Chromium binaries, `DevToolsActivePort` presence/readability),
//!   and, when the agent skill pack is installed, its version and the agent
//!   folders that hold a stale copy of it.
//! - **Windows**: interactive desktop session detection (Session 0 warning),
//!   UI Automation COM availability, top-level window enumeration count.
//! - **Linux**: the session as the driver routes it (X11, Wayland through
//!   XWayland, or the opted-in native Wayland backend), top-level window
//!   enumeration over that route, AT-SPI bus availability hint.
//! - **macOS**: existing legacy-cleanup steps (LaunchAgent plist + update
//!   script), Accessibility and Screen Recording grants, input state, and other
//!   copies of the app.

use cua_driver_core::daemon::{probe_presence, DaemonPresence};
use std::path::{Path, PathBuf};

/// Probe outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Err,
}

impl Status {
    fn tag(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Err => "err",
        }
    }
}

/// One probe result.
#[derive(Debug, Clone)]
pub struct Probe {
    /// Short stable label (e.g. `"binary"`, `"home dir"`).
    pub label: String,
    pub status: Status,
    /// One-line summary printed next to the tag.
    pub message: String,
    /// Optional multi-line detail (continuation lines indented under the
    /// summary in text mode, separate JSON field in `--json` mode).
    pub detail: Option<String>,
    /// Machine-readable probe values, when available.
    pub data: Option<serde_json::Value>,
}

impl Probe {
    pub fn ok(label: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Ok,
            message: message.into(),
            detail: None,
            data: None,
        }
    }
    pub fn warn(label: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Warn,
            message: message.into(),
            detail: None,
            data: None,
        }
    }
    pub fn err(label: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Err,
            message: message.into(),
            detail: None,
            data: None,
        }
    }
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Aggregated probe results for one `doctor` run.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub probes: Vec<Probe>,
}

impl Report {
    pub fn push(&mut self, probe: Probe) {
        self.probes.push(probe);
    }

    /// True iff at least one probe is `Status::Err`. Drives the process
    /// exit code — warnings never fail the run.
    pub fn has_errors(&self) -> bool {
        self.probes.iter().any(|p| p.status == Status::Err)
    }

    /// Plain-text rendering. Each probe is one summary line; multi-line
    /// `detail` blocks are indented underneath.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for probe in &self.probes {
            out.push_str(&format!(
                "[{tag:<4}] {label}: {msg}\n",
                tag = probe.status.tag(),
                label = probe.label,
                msg = probe.message,
            ));
            if let Some(detail) = &probe.detail {
                for line in detail.lines() {
                    out.push_str("         ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out
    }

    /// JSON rendering: `{ "probes": [...], "ok": bool }`. Each probe is
    /// `{ "label", "status", "message" }` with optional `detail` and `data`.
    pub fn to_json(&self) -> serde_json::Value {
        let probes: Vec<serde_json::Value> = self
            .probes
            .iter()
            .map(|p| {
                let mut obj = serde_json::Map::new();
                obj.insert("label".into(), serde_json::Value::String(p.label.clone()));
                obj.insert(
                    "status".into(),
                    serde_json::Value::String(p.status.tag().into()),
                );
                obj.insert(
                    "message".into(),
                    serde_json::Value::String(p.message.clone()),
                );
                if let Some(d) = &p.detail {
                    obj.insert("detail".into(), serde_json::Value::String(d.clone()));
                }
                if let Some(data) = &p.data {
                    obj.insert("data".into(), data.clone());
                }
                serde_json::Value::Object(obj)
            })
            .collect();
        serde_json::json!({
            "ok": !self.has_errors(),
            "probes": probes,
            // The running binary's identity (source revision, sha256 of the
            // executable): what `cua doctor --expect cua-driver=...` checks.
            "build": cua_driver_core::build_info::current(),
        })
    }
}

// ── Cross-platform probes ─────────────────────────────────────────────────

/// Probe: version + target triple — the same string `cua-driver --version`
/// returns, plus the build-time target so the user can sanity-check arch.
fn probe_version() -> Probe {
    let version = env!("CARGO_PKG_VERSION");
    let target = build_target_triple();
    let build = cua_driver_core::build_info::current();
    let git = if build.git_sha.is_empty() {
        "unknown".to_owned()
    } else {
        build.git_sha.chars().take(12).collect()
    };
    Probe::ok("binary", format!("cua-driver {version} ({target})")).with_detail(format!(
        "git: {git}\nsha256: {}",
        if build.exe_sha256.is_empty() {
            "unreadable"
        } else {
            &build.exe_sha256
        }
    ))
}

/// Build-time target triple. We don't have a `built` crate dependency, so
/// we synthesise `<arch>-<os>` which is enough to disambiguate the host
/// without adding a new transitive dep.
fn build_target_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Probe: where the binary lives on disk. Resolves symlinks (e.g. the
/// `~/.local/bin/cua-driver -> packages/current/cua-driver` chain) so the
/// user sees the actual versioned release dir.
fn probe_install_layout() -> Probe {
    let exe = std::env::current_exe();
    match exe {
        Err(e) => Probe::err("install dir", format!("could not resolve current_exe: {e}")),
        Ok(path) => {
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let mut detail = String::new();
            if path != canonical {
                detail.push_str(&format!("argv exe:  {}\n", path.display()));
                detail.push_str(&format!("resolved:  {}", canonical.display()));
            } else {
                detail.push_str(&format!("path: {}", canonical.display()));
            }
            Probe::ok("install dir", canonical.display().to_string()).with_detail(detail)
        }
    }
}

/// Probe: the package home (`~/.cua-driver`, or `CUA_DRIVER_RS_HOME` as the
/// installers honor it) — counts cached release dirs so the user can
/// sanity-check `CUA_DRIVER_RS_KEEP_VERSIONS` is doing the right thing, and
/// names where `config.json` lives when that is somewhere else.
fn probe_home_dir(cua_home: Option<&Path>, config_home: Option<&Path>) -> Probe {
    let Some(cua_home) = cua_home else {
        return Probe::warn("home dir", "neither HOME nor USERPROFILE set");
    };
    let with_config = |probe: Probe| match config_home {
        Some(config_home) if config_home != cua_home => probe.with_detail(format!(
            "config.json: {}",
            config_home.join("config.json").display()
        )),
        _ => probe,
    };
    if !cua_home.exists() {
        return with_config(Probe::warn(
            "home dir",
            format!(
                "{} does not exist yet (created on first run)",
                cua_home.display()
            ),
        ));
    }
    let releases = cua_home.join("packages").join("releases");
    // Only count subdirectories — bare files inside `releases/` (stray
    // download artifacts, lock files, .DS_Store) are not actual cached
    // versions and shouldn't inflate the "release dir(s) cached" metric.
    let release_count = std::fs::read_dir(&releases)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.metadata().map(|m| m.is_dir()).unwrap_or(false))
                .count()
        })
        .unwrap_or(0);
    with_config(Probe::ok(
        "home dir",
        format!(
            "{} ({release_count} release dir{} cached)",
            cua_home.display(),
            if release_count == 1 { "" } else { "s" },
        ),
    ))
}

/// Probe the installed agent skill pack: whether it matches this binary, and
/// whether an agent still reads a plain copy that `skills update` cannot reach.
/// Nobody has to use the skill pack, so an absent one adds no probe and drift
/// only warns.
fn append_skill_pack_probes(report: &mut Report, pack: Option<&crate::skills::InstalledPack>) {
    let Some(pack) = pack else { return };
    let driver = env!("CARGO_PKG_VERSION");
    // A nightly binary may embed the pack under its base version; the pack a
    // binary carries always matches it.
    let embedded = cua_driver_core::mcp_skills::embedded_file("SKILL.md")
        .and_then(|text| cua_driver_core::mcp_skills::installed_skill_version(text).ok())
        .flatten();
    let current = |version: Option<&str>| {
        version.is_some_and(|v| v == driver || Some(v) == embedded.as_deref())
    };
    let cli = crate::bundle::cli_name();
    let shown = |version: Option<&str>| version.unwrap_or("unknown version").to_owned();

    let path = pack.path.display();
    let version = pack.version.as_deref();
    let up_to_date = current(version);
    let mut probe = if up_to_date {
        Probe::ok("skill pack", format!("{} at {path}", shown(version)))
    } else {
        Probe::warn(
            "skill pack",
            format!(
                "{} at {path} does not match cua-driver {driver}",
                shown(version)
            ),
        )
        .with_detail(match &pack.linked_to {
            Some(target) => format!(
                "It is a link to {}, which `{cli} skills update` leaves alone. Update that folder.",
                target.display()
            ),
            None => format!("Refresh it: {cli} skills update"),
        })
    };
    probe.data = Some(serde_json::json!({
        "path": pack.path,
        "version": pack.version,
        "driver_version": driver,
        "up_to_date": up_to_date,
    }));
    report.push(probe);

    let mut stale = Vec::new();
    let mut notes = Vec::new();
    for link in &pack.links {
        if let crate::skills::LinkState::Copy { version } = &link.state {
            if !current(version.as_deref()) {
                stale.push(serde_json::json!({
                    "agents": link.labels,
                    "path": link.path,
                    "version": version,
                }));
            }
        }
        // An outdated pack is itself about to become this driver's version.
        notes.extend(link.problem(if up_to_date { version } else { Some(driver) }));
    }
    let mut probe = match stale.len() {
        0 => Probe::ok("agent skills", "no stale skill copies in agent folders"),
        count => Probe::warn(
            "agent skills",
            format!(
                "{count} agent folder{} a stale skill copy that will not receive updates",
                if count == 1 { " holds" } else { "s hold" }
            ),
        ),
    };
    if !notes.is_empty() {
        probe = probe.with_detail(notes.join("\n"));
    }
    probe.data = Some(serde_json::json!({ "stale_copies": stale }));
    report.push(probe);
}

fn probe_daemon(socket: &str, presence: DaemonPresence) -> Probe {
    let label = "daemon";
    match presence {
        DaemonPresence::Serving { pid, .. } => {
            Probe::ok(label, format!("running on {socket} (pid {pid})"))
        }
        DaemonPresence::Absent => Probe::ok(label, format!("not running on {socket}")),
        DaemonPresence::Starting { .. } => {
            Probe::warn(label, format!("starting or stopping on {socket}"))
        }
        DaemonPresence::Stale { .. } => Probe::warn(
            label,
            format!("not running; a stopped daemon left {socket}"),
        )
        .with_detail("The next `cua-driver serve` clears it."),
    }
}

/// Probe the same effective persisted/environment state as `telemetry status`.
fn probe_telemetry(status: &crate::telemetry::Status) -> Probe {
    if status.enabled {
        let identity = if status.installation_id.is_some() {
            "install-id present"
        } else {
            "install-id not yet generated"
        };
        Probe::ok(
            "telemetry",
            format!("enabled via {} ({identity})", status.source),
        )
    } else {
        Probe::ok(
            "telemetry",
            format!("disabled via {} (installation ID retained)", status.source),
        )
    }
}

// ── Platform-specific probe entry-points ──────────────────────────────────

/// Append every platform-specific probe to the report.
#[cfg(target_os = "windows")]
fn append_platform_probes(report: &mut Report) {
    use platform_windows::diagnostics as diag;

    // Interactive desktop session probe — the critical Windows check. SSH
    // (and most service contexts) land processes in Session 0 with no
    // attached WindowStation+Desktop, which silently breaks every
    // window-driving tool. Surface the misconfiguration directly so users
    // don't waste hours debugging tools that are working as designed.
    let desktop = diag::desktop_state();
    let in_session_0 = match desktop.session_id {
        Some(0) => {
            report.push(
                Probe::warn(
                    "interactive session",
                    "running in Session 0 (services); window-driving tools (list_windows, click, type_text, get_window_state, get_desktop_state) will return empty results — these APIs need an attached interactive desktop.",
                )
                .with_detail(
                    "re-run cua-driver from an interactive logon (RDP, console, or a scheduled task in the user's session) for the GUI tools to function.",
                ),
            );
            true
        }
        Some(sid) => {
            if desktop.has_foreground_window() {
                report.push(Probe::ok(
                    "interactive session",
                    format!(
                        "session {sid} has an attached interactive desktop ({})",
                        desktop.summary()
                    ),
                ));
            } else if desktop.input_desktop_is_default() {
                report.push(
                    Probe::warn(
                        "interactive session",
                        format!(
                            "session {sid}: Default input desktop is reachable but no window is foreground ({})",
                            desktop.summary()
                        ),
                    )
                    .with_detail(
                        "GUI tests can seed foreground by launching their focus sentinel; unattended runners should still validate that the sentinel becomes foreground.",
                    ),
                );
            } else {
                report.push(
                    Probe::warn(
                        "interactive session",
                        format!(
                            "session {sid}: input desktop is not the user Default desktop ({})",
                            desktop.summary()
                        ),
                    )
                    .with_detail(
                        "this usually means the RDP/console session is locked or disconnected; reconnect, use tscon-to-console, or boot the disposable GUI VM with an unlocked console session.",
                    ),
                );
            }
            false
        }
        None => {
            report.push(Probe::warn(
                "interactive session",
                format!(
                    "ProcessIdToSessionId failed — cannot determine session id ({})",
                    desktop.summary()
                ),
            ));
            false
        }
    };

    // COM / UI Automation availability.
    report.push(ui_automation_probe());

    // EnumWindows count — cross-check the session probe. When Session 0
    // is in play, this almost always reports zero visible windows, which
    // reinforces the warning above instead of looking like a separate bug.
    let visible = platform_windows::win32::list_windows(None).len();
    let probe = Probe::ok(
        "EnumWindows visible",
        format!("{visible} window{}", if visible == 1 { "" } else { "s" }),
    );
    let probe = if visible == 0 && in_session_0 {
        probe.with_detail(
            "consistent with the Session 0 warning above — EnumWindows is scoped to the calling session's desktop.",
        )
    } else {
        probe
    };
    report.push(probe);
}

#[cfg(target_os = "windows")]
fn ui_automation_probe() -> Probe {
    use platform_windows::diagnostics as diag;

    match diag::ui_automation_available() {
        Ok(()) => ui_automation_probe_from(Ok(()), false),
        Err(e) => {
            let degraded = diag::is_degraded_ui_automation_error(&e);
            ui_automation_probe_from(Err(e), degraded)
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn ui_automation_probe_from(result: Result<(), String>, degraded: bool) -> Probe {
    match result {
        Ok(()) => Probe::ok("UI Automation", "CoCreateInstance(CUIAutomation) succeeded"),
        Err(e) if degraded => Probe::warn("UI Automation", e),
        Err(e) => Probe::err("UI Automation", e),
    }
}

/// Run `gdbus introspect` against the AT-SPI accessibility bus and report
/// whether it returned success within `timeout`. Any of: spawn failure,
/// timeout elapsed, non-zero exit — all collapse to `false` (the caller
/// only cares about reachability, not the failure mode).
///
/// Kept separate from `append_platform_probes` so it's straightforward to
/// unit-test the timeout path without invoking the full doctor run.
#[cfg(target_os = "linux")]
fn probe_at_spi_bus_via_gdbus(timeout: std::time::Duration) -> bool {
    use std::process::{Command, Stdio};

    let mut child = match Command::new("gdbus")
        .args([
            "introspect",
            "--session",
            "--dest",
            "org.a11y.Bus",
            "--object-path",
            "/org/a11y/bus",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    match wait_for_child(&mut child, timeout) {
        Ok(Some(status)) => status.success(),
        Ok(None) | Err(_) => {
            // Timed out or failed — kill the stuck child so we don't leave a
            // gdbus process hanging around after `doctor` exits.
            let _ = child.kill();
            let _ = child.wait();
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn wait_for_child(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }

        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Ok(None);
        };
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(15)));
    }
}

#[cfg(target_os = "linux")]
fn append_platform_probes(report: &mut Report) {
    // Classify the session the way the driver routes it, not from the raw
    // variables alone: a Wayland session takes the X11 routes through
    // XWayland while the native backend is off.
    let desktop = platform_linux::desktop::desktop();
    let display = std::env::var("DISPLAY").ok().filter(|v| !v.is_empty());
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    report.push(display_server_probe(
        desktop,
        display.as_deref(),
        wayland.as_deref(),
    ));

    // Window enumeration probe, over the route `list_windows` takes. An empty
    // result could mean either an unreachable display or a healthy display
    // with no top-level windows open — `list_windows` doesn't distinguish the
    // two — so the warning hedges instead of asserting a connection failure.
    if matches!(desktop, platform_linux::desktop::Desktop::Wayland(_)) {
        report.push(native_wayland_windows_probe(
            platform_linux::wayland::list_windows_dispatch(None).len(),
        ));
    } else {
        match platform_linux::x11::list_windows(None) {
            v if v.is_empty() => report.push(Probe::warn(
                "X11 connection",
                "no top-level windows returned (possible disconnected or inaccessible X11 display)",
            )),
            v => report.push(Probe::ok(
                "X11 connection",
                format!(
                    "connected, {} visible top-level window{}",
                    v.len(),
                    if v.len() == 1 { "" } else { "s" }
                ),
            )),
        }
    }

    append_kwin_capture_probe(report, desktop);

    // AT-SPI bus probe. We don't link D-Bus directly — instead, check for
    // the AT_SPI_BUS env var which the at-spi daemon advertises when
    // running, and fall back to checking gdbus's view of the
    // org.a11y.Bus name.
    let at_spi_env = std::env::var("AT_SPI_BUS").ok().filter(|v| !v.is_empty());
    match at_spi_env {
        Some(addr) => report.push(Probe::ok(
            "AT-SPI",
            format!("bus address present (AT_SPI_BUS={addr})"),
        )),
        None => {
            // Bounded wait — a hung session bus daemon would otherwise
            // block `doctor` indefinitely. 3s is enough for a healthy
            // gdbus introspect to complete (single round-trip on the
            // session bus) and short enough that a stuck bus surfaces
            // as a warning instead of looking like the binary froze.
            let bus_ok = probe_at_spi_bus_via_gdbus(std::time::Duration::from_secs(3));
            if bus_ok {
                report.push(Probe::ok(
                    "AT-SPI",
                    "org.a11y.Bus reachable via session bus",
                ));
            } else {
                report.push(
                    Probe::warn("AT-SPI", "accessibility bus not reachable")
                        .with_detail(
                            "install at-spi2-core and ensure the user session has D-Bus running for get_window_state to work.",
                        ),
                );
            }
        }
    }
}

/// The display-server probe for a session the driver classified as
/// `desktop`. `display` is a non-empty `DISPLAY`; `wayland` is
/// `WAYLAND_DISPLAY` as set.
#[cfg(target_os = "linux")]
fn display_server_probe(
    desktop: platform_linux::desktop::Desktop,
    display: Option<&str>,
    wayland: Option<&str>,
) -> Probe {
    use platform_linux::desktop::{Desktop, ENABLE_WAYLAND_ENV};
    let w = wayland.unwrap_or_default();
    match (desktop, display) {
        (Desktop::X11, None) => Probe::warn(
            "display server",
            "neither DISPLAY nor WAYLAND_DISPLAY set — window-driving tools will fail",
        )
        .with_detail(
            "run from an interactive X11 or Wayland desktop session, or set DISPLAY or \
             WAYLAND_DISPLAY explicitly.",
        ),
        (Desktop::X11, Some(d)) => Probe::ok("display server", format!("X11 (DISPLAY={d})")),
        (Desktop::XWayland(_), Some(d)) => Probe::ok(
            "display server",
            format!("Wayland+XWayland (WAYLAND_DISPLAY={w}, DISPLAY={d})"),
        )
        .with_detail(format!(
            "Window discovery, capture and input take the X11 routes through XWayland \
             and reach only X11 clients. Set {ENABLE_WAYLAND_ENV}=1 for the native \
             Wayland backend."
        )),
        (Desktop::XWayland(_), None) => Probe::warn(
            "display server",
            format!("Wayland only (WAYLAND_DISPLAY={w}, DISPLAY unset)"),
        )
        .with_detail(format!(
            "Without the native backend, window discovery, capture and input take the X11 \
             routes, which need XWayland. Start your session with XWayland enabled, or set \
             {ENABLE_WAYLAND_ENV}=1 for the native Wayland backend."
        )),
        (Desktop::Wayland(_), display) => Probe::ok(
            "display server",
            match display {
                Some(d) => format!("native Wayland (WAYLAND_DISPLAY={w}, DISPLAY={d})"),
                None => format!("native Wayland (WAYLAND_DISPLAY={w})"),
            },
        )
        .with_detail(format!(
            "The health_report tool's wayland_backend check lists the compositor \
             protocols the native backend can use. Set {ENABLE_WAYLAND_ENV}=0 for the X11 \
             routes instead."
        )),
    }
}

/// The window probe for the native Wayland backend, from the number of
/// top-level windows `list_windows` would return.
#[cfg(target_os = "linux")]
fn native_wayland_windows_probe(count: usize) -> Probe {
    if count == 0 {
        return Probe::warn(
            "Wayland windows",
            "no top-level windows returned (no app window open, or the compositor offers no \
             window listing the native backend can read)",
        );
    }
    Probe::ok(
        "Wayland windows",
        format!(
            "{count} top-level window{}",
            if count == 1 { "" } else { "s" }
        ),
    )
}

#[cfg(target_os = "linux")]
fn append_kwin_capture_probe(report: &mut Report, desktop: platform_linux::desktop::Desktop) {
    use platform_linux::desktop::{Compositor, Desktop};
    use platform_linux::kwin_registration::requires_desktop_entry;
    use platform_linux::wayland::kwin_access::{doctor_status, Entry, Setting};

    let native_wayland = match desktop {
        Desktop::Wayland(Compositor::Other) => true,
        Desktop::XWayland(Compositor::Other) => false,
        _ => return,
    };
    let Some((status, version)) = doctor_status(native_wayland) else {
        return;
    };
    let setting = match status.setting {
        Setting::Off => KwinSetting::Off,
        Setting::On => KwinSetting::On,
        Setting::OverridePortalDeny => KwinSetting::OverridePortalDeny,
    };
    let entry = match status.entry {
        Entry::None => KwinEntryState::Missing,
        Entry::Current(path) => KwinEntryState::Current(path.display().to_string()),
        Entry::Other(path) => KwinEntryState::Other(path.display().to_string()),
        Entry::Ungranted(path) => KwinEntryState::Ungranted(path.display().to_string()),
    };
    let release = version.as_ref().map(|(release, _)| *release);
    let current_exe = std::env::current_exe()
        .ok()
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
        .map(|path| path.display().to_string());
    let input = KwinCaptureProbeInput {
        native_wayland,
        setting,
        kept_off: status.kept_off,
        entry,
        kwin_version: version.map(|(_, text)| text),
        desktop_entry_required: requires_desktop_entry(release),
        current_exe,
    };
    if let Some(probe) = kwin_capture_probe_from(&input) {
        report.push(probe);
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KwinSetting {
    Off,
    On,
    OverridePortalDeny,
}

#[cfg(any(target_os = "linux", test))]
impl KwinSetting {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::OverridePortalDeny => "override-portal-deny",
        }
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum KwinEntryState {
    Missing,
    Current(String),
    Other(String),
    Ungranted(String),
}

#[cfg(any(target_os = "linux", test))]
struct KwinCaptureProbeInput {
    native_wayland: bool,
    setting: KwinSetting,
    kept_off: bool,
    entry: KwinEntryState,
    kwin_version: Option<String>,
    desktop_entry_required: bool,
    current_exe: Option<String>,
}

/// Build the KDE/KWin desktop-entry registration probe from pure `kwin-capture
/// status` data. Returns `None` on non-opted-in XWayland sessions where
/// `kwin-capture` is off and no desktop entry exists.
#[cfg(any(target_os = "linux", test))]
fn kwin_capture_probe_from(input: &KwinCaptureProbeInput) -> Option<Probe> {
    if !input.native_wayland
        && input.setting == KwinSetting::Off
        && matches!(input.entry, KwinEntryState::Missing)
    {
        return None;
    }

    let (entry_state, entry_path) = match &input.entry {
        KwinEntryState::Missing => ("missing", None),
        KwinEntryState::Current(path) => ("current", Some(path.as_str())),
        KwinEntryState::Other(path) => ("other", Some(path.as_str())),
        KwinEntryState::Ungranted(path) => ("ungranted", Some(path.as_str())),
    };
    let on_label = match input.setting {
        KwinSetting::OverridePortalDeny => "on (override-portal-deny)",
        _ => "on",
    };
    let scope = input
        .kwin_version
        .as_deref()
        .map(|version| format!("KWin {version} (6.7 and older)"))
        .unwrap_or_else(|| "KWin 6.7 and older".to_owned());
    let version_label = input
        .kwin_version
        .as_deref()
        .map(|version| format!("KWin {version}"))
        .unwrap_or_else(|| "KWin 6.8 and newer".to_owned());

    let mut details = Vec::new();
    let probe = if input.kept_off {
        details.push(
            "Run `cua-driver kwin-capture on --override-portal-deny` to ignore the saved portal \
             Deny."
                .to_owned(),
        );
        if input.desktop_entry_required {
            match &input.entry {
                KwinEntryState::Current(_) => {}
                KwinEntryState::Missing => details.push(format!(
                    "On {scope}, no desktop entry is registered for this executable; run \
                     `cua-driver kwin-capture on` with this binary to create it."
                )),
                KwinEntryState::Other(path) => details.push(format!(
                    "Desktop entry {path} also names another executable; rerun \
                     `cua-driver kwin-capture on` with this binary to update it."
                )),
                KwinEntryState::Ungranted(path) => details.push(format!(
                    "Desktop entry {path} also doesn't grant window management and ScreenShot2; \
                     rerun `cua-driver kwin-capture on` with this binary to update it."
                )),
            }
        }
        Probe::warn(
            "KWin capture",
            "kept off by a saved desktop portal screenshot Deny (or unanswered permission store)",
        )
    } else if !input.desktop_entry_required {
        let state = if input.setting == KwinSetting::Off {
            "off"
        } else {
            on_label
        };
        match &input.entry {
            KwinEntryState::Current(path) => Probe::ok(
                "KWin capture",
                format!("{state}; desktop entry matches this executable ({path})"),
            ),
            KwinEntryState::Other(path) => {
                details.push(format!(
                    "Desktop entry {path} names another executable (ignored by {version_label}); \
                     rerun `cua-driver kwin-capture on` with this binary to refresh it."
                ));
                Probe::ok(
                    "KWin capture",
                    format!("{state} ({version_label} does not require a desktop entry)"),
                )
            }
            KwinEntryState::Ungranted(path) => {
                details.push(format!(
                    "Desktop entry {path} doesn't grant window management and ScreenShot2 \
                     (ignored by {version_label}); rerun `cua-driver kwin-capture on` with this \
                     binary to refresh it."
                ));
                Probe::ok(
                    "KWin capture",
                    format!("{state} ({version_label} does not require a desktop entry)"),
                )
            }
            KwinEntryState::Missing => {
                if input.setting == KwinSetting::Off {
                    details.push(
                        "Run `cua-driver kwin-capture on` with this binary to enable exact KWin \
                         window listing, capture, and activation."
                            .to_owned(),
                    );
                }
                Probe::ok(
                    "KWin capture",
                    format!("{state} ({version_label} does not require a desktop entry)"),
                )
            }
        }
    } else {
        match (input.setting, &input.entry) {
            (KwinSetting::Off, KwinEntryState::Missing) => {
                details.push(
                    "Run `cua-driver kwin-capture on` with this binary to enable exact KWin \
                     window listing, capture, and activation."
                        .to_owned(),
                );
                Probe::ok("KWin capture", "off")
            }
            (KwinSetting::Off, KwinEntryState::Current(path)) => {
                details.push("Run `cua-driver kwin-capture on` to enable it.".to_owned());
                Probe::ok(
                    "KWin capture",
                    format!("off (desktop entry {path} matches this executable)"),
                )
            }
            (_, KwinEntryState::Current(path)) => Probe::ok(
                "KWin capture",
                format!("{on_label}; desktop entry matches this executable ({path})"),
            ),
            (_, KwinEntryState::Missing) => {
                details.push(format!(
                    "On {scope}, KWin withholds Plasma window management and ScreenShot2 without \
                     a desktop entry naming this executable."
                ));
                details.push(
                    "Run `cua-driver kwin-capture status` and run `cua-driver kwin-capture on` \
                     with this binary."
                        .to_owned(),
                );
                Probe::warn(
                    "KWin capture",
                    format!("{on_label}, but no desktop entry is registered for this executable"),
                )
            }
            (setting, KwinEntryState::Other(path)) => {
                if let Some(exe) = &input.current_exe {
                    details.push(format!("current executable: {exe}"));
                }
                details.push(format!(
                    "On {scope}, desktop-entry grants follow the registered executable path, so \
                     KWin withholds Plasma window management and ScreenShot2 from this binary."
                ));
                details.push(
                    "Run `cua-driver kwin-capture status` and rerun `cua-driver kwin-capture on` \
                     with this binary."
                        .to_owned(),
                );
                let prefix = if setting == KwinSetting::Off {
                    "off; desktop entry".to_owned()
                } else {
                    format!("{on_label}, but desktop entry")
                };
                Probe::warn(
                    "KWin capture",
                    format!("{prefix} {path} names another executable"),
                )
            }
            (setting, KwinEntryState::Ungranted(path)) => {
                if let Some(exe) = &input.current_exe {
                    details.push(format!("current executable: {exe}"));
                }
                details.push(format!(
                    "On {scope}, KWin withholds Plasma window management and ScreenShot2 without \
                     those grants."
                ));
                details.push(
                    "Run `cua-driver kwin-capture status` and rerun `cua-driver kwin-capture on` \
                     with this binary."
                        .to_owned(),
                );
                let prefix = if setting == KwinSetting::Off {
                    "off; desktop entry".to_owned()
                } else {
                    format!("{on_label}, but desktop entry")
                };
                Probe::warn(
                    "KWin capture",
                    format!("{prefix} {path} doesn't grant window management and ScreenShot2"),
                )
            }
        }
    };

    let mut probe = if details.is_empty() {
        probe
    } else {
        probe.with_detail(details.join("\n"))
    };
    probe.data = Some(serde_json::json!({
        "setting": input.setting.as_str(),
        "kept_off": input.kept_off,
        "entry_state": entry_state,
        "entry_path": entry_path,
        "kwin_version": input.kwin_version,
        "desktop_entry_required": input.desktop_entry_required,
    }));
    Some(probe)
}

#[cfg(target_os = "macos")]
fn append_platform_probes(report: &mut Report) {
    // The legacy cleanup behavior — preserved as opportunistic probes so
    // existing users on stale installs still get the cleanup, but the
    // output is now structured.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let legacy_plist = PathBuf::from(format!(
        "{home}/Library/LaunchAgents/com.trycua.cua_driver_updater.plist"
    ));
    append_legacy_cleanup_probes(
        report,
        &legacy_plist,
        Path::new("/usr/local/bin/cua-driver-update"),
    );
    append_permission_probes(report, crate::cli::permissions::current().as_ref());
    append_input_probes(
        report,
        platform_macos::permissions::status::input_monitoring_granted(),
        platform_macos::input::diagnostics::secure_event_input_enabled(),
    );
}

#[cfg(target_os = "macos")]
fn append_input_probes(report: &mut Report, monitoring: bool, secure: Option<bool>) {
    let mut access = Probe::ok(
        "input monitoring",
        if monitoring {
            "granted"
        } else {
            "not granted (optional, not used for sending input)"
        },
    );
    access.data = Some(serde_json::json!({ "input_monitoring": monitoring }));
    report.push(access);

    let mut input = match secure {
        Some(false) => Probe::ok("secure event input", "inactive"),
        Some(true) => Probe::ok(
            "secure event input",
            "active; macOS hides key presses from event listeners, the driver still sends keys",
        ),
        None => Probe::warn(
            "secure event input",
            "unknown; the main thread did not respond",
        ),
    };
    input.data = Some(serde_json::json!({ "secure_event_input_enabled": secure }));
    report.push(input);
}

/// Remove a stale legacy updater LaunchAgent and script, reporting each.
#[cfg(target_os = "macos")]
fn append_legacy_cleanup_probes(report: &mut Report, legacy_plist: &Path, legacy_script: &Path) {
    let legacy_plist_text = legacy_plist.display().to_string();
    let legacy_plist = legacy_plist_text.as_str();
    let legacy_script_text = legacy_script.display().to_string();

    if std::path::Path::new(&legacy_plist).exists() {
        let _ = std::process::Command::new("launchctl")
            .args(["unload", legacy_plist])
            .status();
        match std::fs::remove_file(legacy_plist) {
            Ok(()) => report.push(Probe::ok(
                "legacy LaunchAgent",
                format!("removed stale {legacy_plist}"),
            )),
            Err(e) => report.push(Probe::warn(
                "legacy LaunchAgent",
                format!("could not remove {legacy_plist}: {e}"),
            )),
        }
    } else {
        report.push(Probe::ok("legacy LaunchAgent", "not present"));
    }

    let legacy_script = legacy_script_text.as_str();
    if std::path::Path::new(legacy_script).exists() {
        match std::fs::remove_file(legacy_script) {
            Ok(()) => report.push(Probe::ok(
                "legacy update script",
                format!("removed stale {legacy_script}"),
            )),
            Err(_) => report.push(
                Probe::warn(
                    "legacy update script",
                    format!("{legacy_script} present and root-owned — remove with `sudo rm -f {legacy_script}`"),
                ),
            ),
        }
    } else {
        report.push(Probe::ok("legacy update script", "not present"));
    }
}

/// What macOS grants the installed app, asked the way `permissions status` does.
#[cfg(target_os = "macos")]
fn append_permission_probes(report: &mut Report, status: Option<&serde_json::Value>) {
    let Some(status) = status else {
        report.push(
            Probe::warn("permissions", "Cua Driver did not report them")
                .with_detail("Run `cua-driver permissions status`."),
        );
        return;
    };
    for (label, field) in [
        ("accessibility", "accessibility"),
        ("screen recording", "screen_recording"),
    ] {
        report.push(if status[field] == true {
            Probe::ok(label, "granted")
        } else {
            Probe::warn(label, "not granted").with_detail("Run `cua-driver permissions grant`.")
        });
    }
    if status["screen_recording_capturable"] == false {
        report.push(Probe::warn("capture", "a test screenshot failed"));
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn append_platform_probes(report: &mut Report) {
    report.push(Probe::warn(
        "platform",
        format!(
            "no platform-specific probes implemented for {}",
            std::env::consts::OS
        ),
    ));
}

// ── Read-only browser readiness probes ────────────────────────────────────

const BROWSER_PRODUCTS: &[(&str, cua_driver_core::browser::BrowserProduct)] = &[
    (
        "Google Chrome",
        cua_driver_core::browser::BrowserProduct::GoogleChrome,
    ),
    (
        "Chromium",
        cua_driver_core::browser::BrowserProduct::Chromium,
    ),
    (
        "Microsoft Edge",
        cua_driver_core::browser::BrowserProduct::MicrosoftEdge,
    ),
    ("Brave", cua_driver_core::browser::BrowserProduct::Brave),
    ("Vivaldi", cua_driver_core::browser::BrowserProduct::Vivaldi),
    ("Helium", cua_driver_core::browser::BrowserProduct::Helium),
    ("Dia", cua_driver_core::browser::BrowserProduct::Dia),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum BrowserGrantState {
    DaemonNotRunning,
    DaemonStatusUnavailable(String),
    DaemonGrantsOmitted,
    Granted {
        permission_mode: Option<String>,
        launch_grants: Vec<String>,
        active_grants: Vec<cua_driver_core::browser::grants::GrantStatus>,
    },
    NotGranted {
        permission_mode: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivePortCheck {
    browser: &'static str,
    path: PathBuf,
    status: cua_driver_core::browser::ActivePortStatus,
    profile_dir_exists: bool,
}

#[derive(Debug, Clone)]
struct BrowserProbeInput {
    grant: BrowserGrantState,
    checked_binaries: Vec<PathBuf>,
    detected_binaries: Vec<PathBuf>,
    active_ports: Vec<ActivePortCheck>,
}

fn browser_platform_paths() -> (Vec<PathBuf>, Vec<(&'static str, PathBuf)>) {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        use cua_driver_core::browser::BrowserPlatform;
        #[cfg(target_os = "linux")]
        use platform_linux::browser_platform::LinuxBrowserPlatform as Platform;
        #[cfg(target_os = "macos")]
        use platform_macos::browser::MacOsBrowserPlatform as Platform;
        #[cfg(target_os = "windows")]
        use platform_windows::browser_platform::WindowsBrowserPlatform as Platform;

        let executables = Platform.executables();
        let profiles = BROWSER_PRODUCTS
            .iter()
            .filter_map(|&(name, product)| Some((name, Platform.default_profile(product)?)))
            .collect();
        (executables, profiles)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = BROWSER_PRODUCTS;
        (Vec::new(), Vec::new())
    }
}

fn read_browser_grant_state(socket_path: &str) -> BrowserGrantState {
    match probe_presence(socket_path) {
        DaemonPresence::Absent | DaemonPresence::Stale { .. } => {
            return BrowserGrantState::DaemonNotRunning;
        }
        DaemonPresence::Starting { .. } => {
            return BrowserGrantState::DaemonStatusUnavailable("daemon is starting".to_string());
        }
        DaemonPresence::Serving { .. } => {}
    }
    let status = match cua_driver_core::daemon::request_authorization_status(socket_path) {
        Ok(status) => status,
        Err(error) => return BrowserGrantState::DaemonStatusUnavailable(error.to_string()),
    };
    let permission_mode = status
        .get("permission_mode")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let launch_grants = cua_driver_core::browser::grants::launch_grants_from_status(&status);
    if let Some(active_grants) =
        cua_driver_core::browser::grants::active_grants_from_status(&status)
    {
        if active_grants
            .iter()
            .any(|entry| entry.grant == "existing_profile")
        {
            return BrowserGrantState::Granted {
                permission_mode,
                launch_grants: launch_grants
                    .map(|grants| grants.into_iter().collect())
                    .unwrap_or_default(),
                active_grants,
            };
        }
        return BrowserGrantState::NotGranted { permission_mode };
    }
    let Some(grants) = launch_grants else {
        return BrowserGrantState::DaemonGrantsOmitted;
    };
    if grants.contains("existing_profile") {
        BrowserGrantState::Granted {
            permission_mode,
            launch_grants: grants.into_iter().collect(),
            active_grants: Vec::new(),
        }
    } else {
        BrowserGrantState::NotGranted { permission_mode }
    }
}

fn collect_browser_probe_input() -> BrowserProbeInput {
    let socket = crate::serve::default_socket_path();
    let grant = read_browser_grant_state(&socket);
    let (checked_binaries, profiles) = browser_platform_paths();
    let detected_binaries = checked_binaries
        .iter()
        .filter(|path| path.is_file())
        .cloned()
        .collect();
    let active_ports = profiles
        .into_iter()
        .map(|(browser, profile)| {
            let status = cua_driver_core::browser::probe_active_port(&profile);
            let profile_dir_exists =
                matches!(status, cua_driver_core::browser::ActivePortStatus::NotFound)
                    && profile.is_dir();
            ActivePortCheck {
                browser,
                path: profile.join(cua_driver_core::browser::ACTIVE_PORT),
                status,
                profile_dir_exists,
            }
        })
        .collect();
    BrowserProbeInput {
        grant,
        checked_binaries,
        detected_binaries,
        active_ports,
    }
}

/// Append strictly read-only Browser readiness probes. Never modifies browser
/// files, connects to a debugging endpoint, spawns a browser, or starts a daemon.
fn append_browser_probes(report: &mut Report) {
    let input = collect_browser_probe_input();
    append_browser_probes_from(report, &input, cfg!(target_os = "macos"));
}

fn probe_browser_grant(state: &BrowserGrantState) -> Probe {
    let label = "Browser: existing-profile grant";
    match state {
        BrowserGrantState::Granted {
            permission_mode,
            launch_grants,
            active_grants,
        } => {
            let mode = permission_mode.as_deref().unwrap_or("standard");
            let summary = if active_grants.is_empty() {
                format!("enabled on running daemon (mode: {mode})")
            } else {
                let details: Vec<String> = active_grants
                    .iter()
                    .filter(|entry| entry.grant == "existing_profile")
                    .map(crate::grant::format_grant_status_entry)
                    .collect();
                if details.is_empty() {
                    format!("enabled on running daemon (mode: {mode})")
                } else {
                    format!(
                        "enabled on running daemon ({}; mode: {mode})",
                        details.join("; ")
                    )
                }
            };
            let mut probe = Probe::ok(label, summary);
            probe.data = Some(serde_json::json!({
                "daemon_running": true,
                "existing_profile_grant": true,
                "permission_mode": permission_mode,
                "launch_grants": launch_grants,
                "active_grants": active_grants,
            }));
            probe
        }
        BrowserGrantState::NotGranted { permission_mode } => {
            let mode = permission_mode.as_deref().unwrap_or("standard");
            let (message, detail) = match mode {
                "unrestricted" => (
                    "not set (running daemon is in unrestricted mode)".to_owned(),
                    None,
                ),
                "bounded" => (
                    "not granted (bounded mode uses capability manifest; isolated browsers still work)"
                        .to_owned(),
                    Some(
                        "Add a matching existing_profiles entry to the approved capability manifest \
                         to attach to an existing browser profile."
                            .to_owned(),
                    ),
                ),
                _ => (
                    "not granted (isolated browsers still work)".to_owned(),
                    Some(
                        "To attach to your running browser's profile without restarting, run \
                         `cua-driver grant existing-profile` (add `--browser <name>` to scope it \
                         or `--ttl <dur>` to expire it), or run `cua-driver stop` and restart \
                         the driver with `--grant existing-profile`."
                            .to_owned(),
                    ),
                ),
            };
            let mut probe = Probe::ok(label, message);
            if let Some(detail) = detail {
                probe = probe.with_detail(detail);
            }
            probe.data = Some(serde_json::json!({
                "daemon_running": true,
                "existing_profile_grant": false,
                "permission_mode": permission_mode,
                "launch_grants": [],
                "active_grants": [],
            }));
            probe
        }
        BrowserGrantState::DaemonNotRunning => {
            let mut probe = Probe::ok(
                label,
                "daemon not running (grant at startup or with `cua-driver grant existing-profile` once running)",
            )
            .with_detail(
                "Pass `--grant existing-profile` to `cua-driver mcp` or `cua-driver serve` at \
                 startup, or run `cua-driver grant existing-profile` once the daemon is running \
                 to attach to an existing browser profile; isolated browsers need no grant.",
            );
            probe.data = Some(serde_json::json!({
                "daemon_running": false,
                "existing_profile_grant": null,
            }));
            probe
        }
        BrowserGrantState::DaemonGrantsOmitted => {
            let mut probe = Probe::warn(
                label,
                "unknown (running daemon did not report launch_grants)",
            )
            .with_detail(
                "Restart or update the running daemon so `authorization_status` reports active \
                 launch grants.",
            );
            probe.data = Some(serde_json::json!({
                "daemon_running": true,
                "existing_profile_grant": null,
                "reason": "launch_grants_omitted",
            }));
            probe
        }
        BrowserGrantState::DaemonStatusUnavailable(error) => {
            let mut probe = Probe::warn(
                label,
                "unknown (could not query running daemon authorization status)",
            )
            .with_detail(error.clone());
            probe.data = Some(serde_json::json!({
                "daemon_running": true,
                "existing_profile_grant": null,
                "error": error,
            }));
            probe
        }
    }
}

fn probe_browser_binaries(checked: &[PathBuf], detected: &[PathBuf]) -> Probe {
    let label = "Browser: Chromium binaries";
    let detected_strings: Vec<String> = detected
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let checked_strings: Vec<String> = checked
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let mut probe = if detected.is_empty() {
        Probe::warn(label, "none found in standard locations").with_detail(
            "Install Google Chrome, Microsoft Edge, Brave, or Chromium for isolated or CDP \
             browser automation.",
        )
    } else {
        Probe::ok(
            label,
            format!(
                "{} found",
                if detected.len() == 1 {
                    "1 binary".to_owned()
                } else {
                    format!("{} binaries", detected.len())
                }
            ),
        )
        .with_detail(detected_strings.join("\n"))
    };
    probe.data = Some(serde_json::json!({
        "detected": detected_strings,
        "checked": checked_strings,
    }));
    probe
}

fn probe_browser_active_ports(checks: &[ActivePortCheck], is_macos: bool) -> Probe {
    use cua_driver_core::browser::ActivePortStatus;

    let label = "Browser: DevToolsActivePort";
    let mut readable = Vec::new();
    let mut denied = Vec::new();
    let mut invalid_or_err = Vec::new();
    let mut details = Vec::new();
    let mut entries = Vec::new();

    for check in checks {
        let path = check.path.display().to_string();
        match &check.status {
            ActivePortStatus::Readable(port) => {
                readable.push(check.browser);
                details.push(format!(
                    "{}: readable on port {port} ({path}; may be stale if browser is closed)",
                    check.browser
                ));
                entries.push(serde_json::json!({
                    "browser": check.browser,
                    "path": path,
                    "status": "readable",
                    "port": port,
                }));
            }
            ActivePortStatus::PermissionDenied => {
                denied.push(check.browser);
                details.push(format!("{}: permission denied ({path})", check.browser));
                entries.push(serde_json::json!({
                    "browser": check.browser,
                    "path": path,
                    "status": "permission_denied",
                }));
            }
            ActivePortStatus::Invalid => {
                invalid_or_err.push(check.browser);
                details.push(format!(
                    "{}: present but unreadable/malformed ({path})",
                    check.browser
                ));
                entries.push(serde_json::json!({
                    "browser": check.browser,
                    "path": path,
                    "status": "invalid",
                }));
            }
            ActivePortStatus::Error(error) => {
                invalid_or_err.push(check.browser);
                details.push(format!("{}: error ({path}): {error}", check.browser));
                entries.push(serde_json::json!({
                    "browser": check.browser,
                    "path": path,
                    "status": "error",
                    "error": error,
                }));
            }
            ActivePortStatus::NotFound if check.profile_dir_exists => {
                details.push(format!(
                    "{}: not present (remote debugging off or not started with it)",
                    check.browser
                ));
                entries.push(serde_json::json!({
                    "browser": check.browser,
                    "path": path,
                    "status": "absent",
                }));
            }
            ActivePortStatus::NotFound => {}
        }
    }

    let mut probe = if !denied.is_empty() {
        if is_macos {
            details.push(
                "On macOS, grant Full Disk Access to Cua Driver in System Settings > Privacy & \
                 Security > Full Disk Access, or use an isolated browser instead."
                    .to_owned(),
            );
        } else {
            details.push(
                "Check filesystem permissions on the browser profile directory, or use an \
                 isolated browser instead."
                    .to_owned(),
            );
        }
        Probe::warn(
            label,
            format!("permission denied for {}", denied.join(", ")),
        )
    } else if !readable.is_empty() {
        Probe::ok(label, format!("readable for {}", readable.join(", ")))
    } else if !invalid_or_err.is_empty() {
        Probe::warn(
            label,
            format!(
                "present but invalid/unreadable for {}",
                invalid_or_err.join(", ")
            ),
        )
    } else {
        details.push(
            "Enable remote debugging at chrome://inspect/#remote-debugging (or edge://, brave://, \
             helium://) to attach to an existing profile, or use an isolated browser."
                .to_owned(),
        );
        Probe::ok(label, "none found (remote debugging off)")
    };

    if !details.is_empty() {
        probe = probe.with_detail(details.join("\n"));
    }
    probe.data = Some(serde_json::json!({ "profiles": entries }));
    probe
}

fn append_browser_probes_from(report: &mut Report, input: &BrowserProbeInput, is_macos: bool) {
    report.push(probe_browser_grant(&input.grant));
    report.push(probe_browser_binaries(
        &input.checked_binaries,
        &input.detected_binaries,
    ));
    report.push(probe_browser_active_ports(&input.active_ports, is_macos));
}

// ── Public entry point ────────────────────────────────────────────────────

/// Run every probe and return the aggregated report. `fix` also repairs what
/// can be repaired safely: on macOS it makes LaunchServices forget every other
/// copy of the app (no files are deleted).
pub fn run(fix: bool) -> Report {
    let paths = crate::bundle::app_paths();
    let mut report = assemble(
        paths.package_home.as_deref(),
        paths.home.as_deref(),
        &crate::telemetry::status(),
        append_platform_probes,
    );
    append_browser_probes(&mut report);
    append_skill_pack_probes(&mut report, crate::skills::installed_pack().as_ref());
    #[cfg(target_os = "macos")]
    append_install_hygiene_probes(&mut report, fix);
    #[cfg(not(target_os = "macos"))]
    let _ = fix;
    report
}

/// macOS: symlinked app-bundle check, other copies of the app that macOS can
/// launch instead of the installed one, and permission rows (system and user
/// TCC databases) tied to another path or version.
#[cfg(target_os = "macos")]
fn append_install_hygiene_probes(report: &mut Report, fix: bool) {
    use crate::duplicate_copies as copies;

    let active = PathBuf::from(crate::bundle::app_bundle_path());
    let app_name = crate::bundle::app_name();
    let cli_name = crate::bundle::cli_name();
    let bundle_id = crate::bundle::bundle_id();

    let current_exe = std::env::current_exe().ok();
    for probe in copies::app_bundle_probes(&active, current_exe.as_deref(), app_name, cli_name) {
        report.push(probe);
    }

    let (registered, indexed_only): (Vec<_>, Vec<_>) =
        copies::discover(&active, bundle_id, &copies::run_program)
            .into_iter()
            .partition(|copy| copy.registered);
    let fixed = if fix && !registered.is_empty() {
        let outcomes = copies::unregister(&registered, &copies::run_program);
        // What LaunchServices still has registered after the fix.
        let remaining: Vec<_> = copies::discover(&active, bundle_id, &copies::run_program)
            .into_iter()
            .filter(|copy| copy.registered)
            .collect();
        Some((outcomes, remaining))
    } else {
        None
    };
    report.push(copies::duplicate_probe(
        &active,
        app_name,
        &registered,
        &indexed_only,
        fixed
            .as_ref()
            .map(|(outcomes, remaining)| (outcomes.as_slice(), remaining.as_slice())),
    ));

    let executable = active.join("Contents/MacOS").join(cli_name);
    let user_home = crate::bundle::app_paths().user_home;
    let tcc_checks = copies::read_tcc_databases(user_home.as_deref(), &copies::run_program_result);
    report.push(copies::permission_row_probe(
        &executable,
        &tcc_checks,
        |bundle| copies::bundle_version_of(bundle, &copies::run_program),
    ));
}

/// The cross-platform probes over explicit host inputs, then `platform`'s.
fn assemble(
    cua_home: Option<&Path>,
    config_home: Option<&Path>,
    telemetry: &crate::telemetry::Status,
    platform: impl FnOnce(&mut Report),
) -> Report {
    let mut report = Report::default();
    report.push(probe_version());
    report.push(probe_install_layout());
    report.push(probe_home_dir(cua_home, config_home));
    let socket = crate::serve::default_socket_path();
    report.push(probe_daemon(&socket, probe_presence(&socket)));
    report.push(probe_telemetry(telemetry));
    platform(&mut report);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_to_text_renders_status_tag_and_message() {
        let mut r = Report::default();
        r.push(Probe::ok("a", "alpha"));
        r.push(Probe::warn("b", "bravo").with_detail("two\nlines"));
        r.push(Probe::err("c", "charlie"));
        let text = r.to_text();
        assert!(text.contains("[ok  ] a: alpha"));
        assert!(text.contains("[warn] b: bravo"));
        assert!(text.contains("         two"));
        assert!(text.contains("         lines"));
        assert!(text.contains("[err ] c: charlie"));
    }

    #[test]
    fn report_to_json_marks_ok_false_when_any_error() {
        let mut r = Report::default();
        r.push(Probe::ok("a", "alpha"));
        r.push(Probe::err("b", "bravo"));
        let json = r.to_json();
        assert_eq!(json["ok"], serde_json::Value::Bool(false));
        assert_eq!(json["probes"].as_array().unwrap().len(), 2);
        assert_eq!(json["probes"][1]["status"], "err");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wait_for_child_reports_exit() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let status = wait_for_child(&mut child, std::time::Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wait_for_child_times_out() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let status = wait_for_child(&mut child, std::time::Duration::from_millis(10)).unwrap();
        assert!(status.is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Every session kind `doctor` can classify, as the driver routes it.
    #[cfg(target_os = "linux")]
    #[test]
    fn display_server_probe_follows_the_driver_route() {
        use platform_linux::desktop::{Compositor, Desktop, ENABLE_WAYLAND_ENV};
        let opt_in = format!("{ENABLE_WAYLAND_ENV}=1");
        let detail = |probe: &Probe| probe.detail.clone().unwrap_or_default();

        let none = display_server_probe(Desktop::X11, None, None);
        assert_eq!(none.status, Status::Warn);
        assert!(none
            .message
            .starts_with("neither DISPLAY nor WAYLAND_DISPLAY"));

        let x11 = display_server_probe(Desktop::X11, Some(":0"), None);
        assert_eq!(
            (x11.status, x11.message.as_str()),
            (Status::Ok, "X11 (DISPLAY=:0)")
        );

        let xwayland = display_server_probe(
            Desktop::XWayland(Compositor::Other),
            Some(":1"),
            Some("wayland-0"),
        );
        assert_eq!(xwayland.status, Status::Ok);
        assert_eq!(
            xwayland.message,
            "Wayland+XWayland (WAYLAND_DISPLAY=wayland-0, DISPLAY=:1)"
        );
        assert!(detail(&xwayland).contains(&opt_in), "{xwayland:?}");

        // With the backend off, a Wayland-only session has no route: it needs
        // XWayland or the native backend, and the warning names both.
        let wayland_only = display_server_probe(
            Desktop::XWayland(Compositor::Other),
            None,
            Some("wayland-0"),
        );
        assert_eq!(wayland_only.status, Status::Warn);
        assert_eq!(
            wayland_only.message,
            "Wayland only (WAYLAND_DISPLAY=wayland-0, DISPLAY unset)"
        );
        assert!(
            detail(&wayland_only).contains("XWayland"),
            "{wayland_only:?}"
        );
        assert!(detail(&wayland_only).contains(&opt_in), "{wayland_only:?}");

        // With the backend on, it is the route: no XWayland needed, with or
        // without a DISPLAY beside it. The detail names the way back.
        let opt_out = format!("{ENABLE_WAYLAND_ENV}=0");
        let native =
            display_server_probe(Desktop::Wayland(Compositor::Other), None, Some("wayland-1"));
        assert_eq!(native.status, Status::Ok);
        assert_eq!(native.message, "native Wayland (WAYLAND_DISPLAY=wayland-1)");
        assert!(!detail(&native).contains("XWayland"), "{native:?}");
        assert!(detail(&native).contains(&opt_out), "{native:?}");
        let hybrid = display_server_probe(
            Desktop::Wayland(Compositor::Hyprland),
            Some(":1"),
            Some("wayland-1"),
        );
        assert_eq!(hybrid.status, Status::Ok);
        assert_eq!(
            hybrid.message,
            "native Wayland (WAYLAND_DISPLAY=wayland-1, DISPLAY=:1)"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_wayland_window_probe_counts_what_list_windows_would_return() {
        let empty = native_wayland_windows_probe(0);
        assert_eq!(
            (empty.label.as_str(), empty.status),
            ("Wayland windows", Status::Warn)
        );
        let one = native_wayland_windows_probe(1);
        assert_eq!(
            (one.status, one.message.as_str()),
            (Status::Ok, "1 top-level window")
        );
        let two = native_wayland_windows_probe(2);
        assert_eq!(
            (two.status, two.message.as_str()),
            (Status::Ok, "2 top-level windows")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn input_probes_warn_only_when_the_state_is_unknown() {
        let probes = |monitoring, secure| {
            let mut report = Report::default();
            append_input_probes(&mut report, monitoring, secure);
            let json = report.to_json();
            assert_eq!(json["ok"], true);
            json["probes"].clone()
        };

        let active = probes(false, Some(true));
        assert_eq!(active[0]["status"], "ok");
        assert_eq!(active[0]["data"]["input_monitoring"], false);
        assert_eq!(active[1]["status"], "ok");
        assert_eq!(active[1]["data"]["secure_event_input_enabled"], true);

        let unknown = probes(true, None);
        assert_eq!(unknown[0]["status"], "ok");
        assert_eq!(unknown[1]["status"], "warn");
        assert!(unknown[1]["data"]["secure_event_input_enabled"].is_null());
    }

    #[test]
    fn home_dir_probe_reports_the_package_home_and_where_config_lives() {
        let package_home = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(package_home.path().join("packages/releases/1.0.0")).unwrap();

        let split = probe_home_dir(Some(package_home.path()), Some(config_home.path()));
        assert_eq!(split.status, Status::Ok);
        assert_eq!(
            split.message,
            format!("{} (1 release dir cached)", package_home.path().display())
        );
        assert_eq!(
            split.detail.as_deref(),
            Some(
                format!(
                    "config.json: {}",
                    config_home.path().join("config.json").display()
                )
                .as_str()
            )
        );

        let missing = package_home.path().join("not-yet");
        let warned = probe_home_dir(Some(&missing), Some(config_home.path()));
        assert_eq!(warned.status, Status::Warn);
        assert_eq!(split.detail, warned.detail);

        let same = probe_home_dir(Some(package_home.path()), Some(package_home.path()));
        assert_eq!(same.detail, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_cleanup_removes_only_the_given_script() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("absent.plist");
        let script = dir.path().join("cua-driver-update");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let mut report = Report::default();
        append_legacy_cleanup_probes(&mut report, &plist, &script);
        assert!(!script.exists(), "the stale script is removed");
        let labels: Vec<_> = report.probes.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["legacy LaunchAgent", "legacy update script"]);
        assert_eq!(report.probes[0].message, "not present");
        assert!(report.probes[1].message.starts_with("removed stale "));
    }

    #[test]
    fn degraded_ui_automation_does_not_fail_doctor() {
        let ok = ui_automation_probe_from(Ok(()), false);
        assert_eq!(ok.status, Status::Ok);
        assert_eq!(ok.message, "CoCreateInstance(CUIAutomation) succeeded");

        let mut report = Report::default();
        for error in [
            "UI Automation health probe exceeded 4000ms; UI Automation did not answer in time. Window listing still uses Win32, and targeted UIA tools remain unaffected while this probe is running.",
            "UI Automation is busy with an earlier timed-out health probe; window listing still uses Win32.",
        ] {
            let probe = ui_automation_probe_from(Err(error.to_owned()), true);
            assert_eq!(probe.status, Status::Warn);
            assert_eq!(probe.message, error);
            report.push(probe);
        }
        assert!(!report.has_errors());
        assert_eq!(report.to_json()["ok"], serde_json::Value::Bool(true));
    }

    #[test]
    fn genuine_ui_automation_failures_still_fail_doctor() {
        for error in [
            "CoCreateInstance(CUIAutomation) failed: Class not registered (0x80040154)",
            "GetRootElementBuildCache: 0x80004005",
            "UI Automation health worker is unavailable",
        ] {
            let probe = ui_automation_probe_from(Err(error.to_owned()), false);
            assert_eq!(probe.status, Status::Err);
            assert_eq!(probe.message, error);
        }
    }

    #[test]
    fn kwin_capture_probe_reports_matching_stale_missing_and_ungranted_entries() {
        let entry_path = "/home/u/.local/share/applications/ai.cua.driver.desktop";
        let input = |setting, entry| KwinCaptureProbeInput {
            native_wayland: true,
            setting,
            kept_off: false,
            entry,
            kwin_version: Some("6.6.7".to_owned()),
            desktop_entry_required: true,
            current_exe: Some("/opt/tools/cua-driver-0.76.3-linux-x64".to_owned()),
        };

        let matching = kwin_capture_probe_from(&input(
            KwinSetting::On,
            KwinEntryState::Current(entry_path.into()),
        ))
        .unwrap();
        assert_eq!(matching.status, Status::Ok);
        assert!(matching.message.contains("matches this executable"));
        assert_eq!(matching.data.as_ref().unwrap()["entry_state"], "current");

        let stale = kwin_capture_probe_from(&input(
            KwinSetting::On,
            KwinEntryState::Other(entry_path.into()),
        ))
        .unwrap();
        assert_eq!(stale.status, Status::Warn);
        assert!(stale.message.contains("names another executable"));
        let stale_detail = stale.detail.as_deref().unwrap_or("");
        assert!(
            stale_detail.contains("cua-driver-0.76.3-linux-x64"),
            "{stale_detail}"
        );
        assert!(stale_detail.contains("KWin 6.6.7"), "{stale_detail}");
        assert!(
            stale_detail.contains("`cua-driver kwin-capture status`"),
            "{stale_detail}"
        );
        assert!(
            stale_detail.contains("rerun `cua-driver kwin-capture on` with this binary"),
            "{stale_detail}"
        );
        assert_eq!(stale.data.as_ref().unwrap()["entry_state"], "other");

        let missing =
            kwin_capture_probe_from(&input(KwinSetting::On, KwinEntryState::Missing)).unwrap();
        assert_eq!(missing.status, Status::Warn);
        assert!(missing.message.contains("no desktop entry"));
        let missing_detail = missing.detail.as_deref().unwrap_or("");
        assert!(
            missing_detail.contains("`cua-driver kwin-capture on` with this binary"),
            "{missing_detail}"
        );

        let ungranted = kwin_capture_probe_from(&input(
            KwinSetting::OverridePortalDeny,
            KwinEntryState::Ungranted(entry_path.into()),
        ))
        .unwrap();
        assert_eq!(ungranted.status, Status::Warn);
        assert!(ungranted.message.starts_with("on (override-portal-deny)"));
        assert!(ungranted
            .message
            .contains("doesn't grant window management and ScreenShot2"));

        // Off with no desktop entry is the default and stays ok on native Wayland,
        // and is omitted on non-opted-in XWayland.
        let off_native =
            kwin_capture_probe_from(&input(KwinSetting::Off, KwinEntryState::Missing)).unwrap();
        assert_eq!(off_native.status, Status::Ok);
        assert_eq!(off_native.message, "off");

        let mut off_xwayland = input(KwinSetting::Off, KwinEntryState::Missing);
        off_xwayland.native_wayland = false;
        assert!(kwin_capture_probe_from(&off_xwayland).is_none());

        // A stale desktop entry on disk still warns on XWayland even when the switch is off.
        let mut stale_xwayland = input(KwinSetting::Off, KwinEntryState::Other(entry_path.into()));
        stale_xwayland.native_wayland = false;
        let stale_xwayland_probe = kwin_capture_probe_from(&stale_xwayland).unwrap();
        assert_eq!(stale_xwayland_probe.status, Status::Warn);
        assert!(stale_xwayland_probe
            .message
            .contains("names another executable"));
    }

    #[test]
    fn kwin_capture_probe_avoids_false_warning_on_kwin_6_8_and_reports_portal_deny() {
        let entry_path = "/home/u/.local/share/applications/ai.cua.driver.desktop";
        for entry in [
            KwinEntryState::Missing,
            KwinEntryState::Other(entry_path.into()),
            KwinEntryState::Ungranted(entry_path.into()),
            KwinEntryState::Current(entry_path.into()),
        ] {
            let probe = kwin_capture_probe_from(&KwinCaptureProbeInput {
                native_wayland: true,
                setting: KwinSetting::On,
                kept_off: false,
                entry: entry.clone(),
                kwin_version: Some("6.8.2".to_owned()),
                desktop_entry_required: false,
                current_exe: None,
            })
            .unwrap();
            assert_eq!(probe.status, Status::Ok, "{entry:?}: {probe:?}");
            assert_eq!(
                probe.data.as_ref().unwrap()["desktop_entry_required"],
                false
            );
        }

        // Portal screenshot Deny still warns on every KWin release, and mentions a stale entry
        // when the desktop entry is required.
        let denied = kwin_capture_probe_from(&KwinCaptureProbeInput {
            native_wayland: true,
            setting: KwinSetting::On,
            kept_off: true,
            entry: KwinEntryState::Other(entry_path.into()),
            kwin_version: Some("6.6.7".to_owned()),
            desktop_entry_required: true,
            current_exe: None,
        })
        .unwrap();
        assert_eq!(denied.status, Status::Warn);
        let detail = denied.detail.as_deref().unwrap_or("");
        assert!(detail.contains("--override-portal-deny"), "{detail}");
        assert!(detail.contains("names another executable"), "{detail}");
    }

    #[test]
    fn browser_probes_report_grant_binaries_and_active_port_without_failing_doctor() {
        use cua_driver_core::browser::ActivePortStatus;

        let input = BrowserProbeInput {
            grant: BrowserGrantState::NotGranted {
                permission_mode: Some("standard".into()),
            },
            checked_binaries: vec![PathBuf::from(
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            )],
            detected_binaries: vec![],
            active_ports: vec![ActivePortCheck {
                browser: "Google Chrome",
                path: PathBuf::from("/var/empty/Chrome/DevToolsActivePort"),
                status: ActivePortStatus::PermissionDenied,
                profile_dir_exists: false,
            }],
        };
        let mut report = Report::default();
        append_browser_probes_from(&mut report, &input, true);
        assert!(!report.has_errors(), "browser probes must never return Err");
        assert_eq!(report.probes.len(), 3);
        assert_eq!(report.probes[0].status, Status::Ok);
        assert!(report.probes[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("--grant existing-profile"));
        assert_eq!(report.probes[1].status, Status::Warn);
        assert_eq!(report.probes[2].status, Status::Warn);
        let detail = report.probes[2].detail.as_deref().unwrap();
        assert!(detail.contains("Full Disk Access"), "{detail}");

        // Non-macOS PermissionDenied gives a filesystem permissions hint instead.
        let linux_port = probe_browser_active_ports(&input.active_ports, false);
        assert_eq!(linux_port.status, Status::Warn);
        assert!(!linux_port
            .detail
            .as_deref()
            .unwrap()
            .contains("Full Disk Access"));

        // Granted + detected binary + readable DevToolsActivePort (and never leaks ws path).
        let ready = BrowserProbeInput {
            grant: BrowserGrantState::Granted {
                permission_mode: Some("standard".into()),
                launch_grants: vec!["existing_profile".into()],
                active_grants: Vec::new(),
            },
            checked_binaries: vec![PathBuf::from("/usr/bin/chromium")],
            detected_binaries: vec![PathBuf::from("/usr/bin/chromium")],
            active_ports: vec![
                ActivePortCheck {
                    browser: "Chromium",
                    path: PathBuf::from("/var/empty/chromium/DevToolsActivePort"),
                    status: ActivePortStatus::Readable(9222),
                    profile_dir_exists: true,
                },
                ActivePortCheck {
                    browser: "Brave",
                    path: PathBuf::from("/var/empty/brave/DevToolsActivePort"),
                    status: ActivePortStatus::NotFound,
                    profile_dir_exists: true,
                },
                ActivePortCheck {
                    browser: "Dia",
                    path: PathBuf::from("/var/empty/dia/DevToolsActivePort"),
                    status: ActivePortStatus::NotFound,
                    profile_dir_exists: false,
                },
            ],
        };
        let mut ready_report = Report::default();
        append_browser_probes_from(&mut ready_report, &ready, true);
        assert!(ready_report.probes.iter().all(|p| p.status == Status::Ok));
        assert!(ready_report.probes[0].message.contains("enabled"));
        assert!(ready_report.probes[1].message.contains("1 binary found"));
        assert!(ready_report.probes[2].message.contains("Chromium"));
        let profiles = ready_report.probes[2].data.as_ref().unwrap()["profiles"]
            .as_array()
            .unwrap();
        assert_eq!(profiles.len(), 2, "absent profile dirs are omitted");
        assert!(!ready_report.to_text().contains("/devtools/browser/"));

        // Omitted launch_grants and unavailable daemon status produce Warn.
        assert_eq!(
            probe_browser_grant(&BrowserGrantState::DaemonGrantsOmitted).status,
            Status::Warn
        );
        assert_eq!(
            probe_browser_grant(&BrowserGrantState::DaemonStatusUnavailable("boom".into())).status,
            Status::Warn
        );
        assert_eq!(
            probe_browser_grant(&BrowserGrantState::DaemonNotRunning).status,
            Status::Ok
        );
        assert!(probe_browser_grant(&BrowserGrantState::NotGranted {
            permission_mode: Some("bounded".into()),
        })
        .message
        .contains("capability manifest"));
        assert!(probe_browser_grant(&BrowserGrantState::NotGranted {
            permission_mode: Some("unrestricted".into()),
        })
        .message
        .contains("unrestricted"));
        assert_eq!(
            probe_browser_active_ports(
                &[ActivePortCheck {
                    browser: "Chrome",
                    path: PathBuf::from("/var/empty/DevToolsActivePort"),
                    status: ActivePortStatus::Invalid,
                    profile_dir_exists: true,
                }],
                true,
            )
            .status,
            Status::Warn
        );
        assert!(probe_browser_active_ports(&[], true)
            .detail
            .as_deref()
            .unwrap()
            .contains("chrome://inspect/#remote-debugging"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_grant_report_agrees_with_the_same_daemons_authorization_status() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _) = crate::probe_sdk().await;
        let daemon = crate::test_support::TestDaemon::start(sdk).await;
        let socket = daemon.socket();
        let status = daemon
            .send(cua_driver_core::daemon::DaemonRequest::authorization_status())
            .await
            .result
            .unwrap();
        let report = tokio::task::spawn_blocking(move || {
            probe_browser_grant(&read_browser_grant_state(socket.to_str().unwrap()))
        })
        .await
        .unwrap()
        .data
        .unwrap();
        assert_eq!(report["daemon_running"], true);
        for key in ["permission_mode", "active_grants", "launch_grants"] {
            assert!(status.get(key).is_some());
            assert_eq!(report[key], status[key], "{key}");
        }
        daemon.stop().await;
    }

    #[test]
    fn browser_grant_probe_stays_read_only_when_daemon_absent() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sock");
        assert_eq!(
            read_browser_grant_state(absent.to_str().unwrap()),
            BrowserGrantState::DaemonNotRunning
        );
        assert!(
            !absent.exists(),
            "doctor must never create a socket or start a daemon"
        );
    }

    #[cfg(unix)]
    #[test]
    fn browser_grant_probe_maps_stale_and_starting_presence() {
        let dir = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = dir.path().join("driver.sock");
        let path = socket.to_str().unwrap();

        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert_eq!(
            read_browser_grant_state(path),
            BrowserGrantState::DaemonNotRunning
        );

        let lock_path = cua_driver_core::paths::AppPaths::pipe_lock_for(path);
        let lock = std::fs::File::create(&lock_path).unwrap();
        lock.lock().unwrap();
        assert_eq!(
            read_browser_grant_state(path),
            BrowserGrantState::DaemonStatusUnavailable("daemon is starting".to_string())
        );
        drop(lock);
    }
}
