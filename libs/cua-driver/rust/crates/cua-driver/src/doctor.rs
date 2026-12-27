// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver doctor`: probes of the install and its environment.
//!
//! Each probe is one line tagged `[ok]`, `[warn]` or `[err]`, or an object with
//! `--json`. Only an `[err]` makes the command fail; a warning can be the
//! expected state, such as no interactive desktop in CI.

mod browser;
#[cfg(target_os = "linux")]
mod kwin;
#[cfg(target_os = "linux")]
#[path = "doctor/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "doctor/macos.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "doctor/windows.rs"]
mod platform;

// Pure enough to test on any Unix host.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod app_bundle;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod command;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod duplicate_copies;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod permission_rows;

use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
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
#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    label: &'static str,
    status: Status,
    message: String,
    /// More lines, indented under the message in text mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    /// Machine-readable values, only in `--json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

impl Probe {
    fn new(status: Status, label: &'static str, message: impl Into<String>) -> Self {
        Self {
            label,
            status,
            message: message.into(),
            detail: None,
            data: None,
        }
    }

    fn ok(label: &'static str, message: impl Into<String>) -> Self {
        Self::new(Status::Ok, label, message)
    }

    fn warn(label: &'static str, message: impl Into<String>) -> Self {
        Self::new(Status::Warn, label, message)
    }

    fn err(label: &'static str, message: impl Into<String>) -> Self {
        Self::new(Status::Err, label, message)
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// The probe results of one `doctor` run.
#[derive(Debug, Default)]
pub struct Report {
    probes: Vec<Probe>,
}

impl Report {
    fn push(&mut self, probe: Probe) {
        self.probes.push(probe);
    }

    /// Whether the command fails. Warnings never do that.
    pub fn has_errors(&self) -> bool {
        self.probes.iter().any(|probe| probe.status == Status::Err)
    }

    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for probe in &self.probes {
            let tag = probe.status.tag();
            text += &format!("[{tag:<4}] {}: {}\n", probe.label, probe.message);
            for line in probe.detail.iter().flat_map(|detail| detail.lines()) {
                text += &format!("         {line}\n");
            }
        }
        text
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": !self.has_errors(),
            "probes": self.probes,
            // The running binary's identity (source revision, sha256 of the
            // executable): what `cua doctor --expect cua-driver=...` checks.
            "build": cua_driver_core::build_info::current(),
        })
    }
}

/// Run every probe. `fix` also repairs what can be repaired safely: on macOS it
/// makes LaunchServices forget every other copy of the app (no files are
/// deleted).
pub fn run(fix: bool) -> Report {
    let paths = crate::bundle::app_paths();
    let mut report = Report {
        probes: vec![
            version_probe(),
            install_layout_probe(),
            home_dir_probe(paths.package_home.as_deref(), paths.home.as_deref()),
            telemetry_probe(&crate::telemetry::status()),
        ],
    };
    platform::append_platform_probes(&mut report);
    browser::append_probes(&mut report);
    #[cfg(target_os = "macos")]
    platform::append_install_hygiene_probes(&mut report, fix);
    #[cfg(not(target_os = "macos"))]
    let _ = fix;
    report
}

fn version_probe() -> Probe {
    let build = cua_driver_core::build_info::current();
    let or = |text: String, fallback: &str| match text.is_empty() {
        true => fallback.to_owned(),
        false => text,
    };
    let git = or(build.git_sha.chars().take(12).collect(), "unknown");
    let sha256 = or(build.exe_sha256.to_string(), "unreadable");
    let message = format!(
        "cua-driver {} ({}-{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        std::env::consts::OS
    );
    Probe::ok("binary", message).with_detail(format!("git: {git}\nsha256: {sha256}"))
}

/// Where the binary is on disk, through the `cua-driver ->
/// packages/current/cua-driver` links, so the versioned release shows.
fn install_layout_probe() -> Probe {
    let label = "install dir";
    let path = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return Probe::err(label, format!("could not resolve current_exe: {error}")),
    };
    let real = canonical(&path);
    let detail = if path == real {
        format!("path: {}", real.display())
    } else {
        format!(
            "argv exe:  {}\nresolved:  {}",
            path.display(),
            real.display()
        )
    };
    Probe::ok(label, real.display().to_string()).with_detail(detail)
}

/// The package home (`~/.cua-driver`, or `CUA_DRIVER_RS_HOME`) and how many
/// releases `CUA_DRIVER_RS_KEEP_VERSIONS` left in it. Names `config.json` when
/// that lives somewhere else.
fn home_dir_probe(package_home: Option<&Path>, config_home: Option<&Path>) -> Probe {
    let label = "home dir";
    let Some(home) = package_home else {
        return Probe::warn(label, "neither HOME nor USERPROFILE set");
    };
    let shown = home.display();
    let probe = if home.exists() {
        // Stray files between the releases are not releases.
        let releases = std::fs::read_dir(home.join("packages/releases"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.metadata().is_ok_and(|metadata| metadata.is_dir()))
            .count();
        let releases = count(releases, "release dir");
        Probe::ok(label, format!("{shown} ({releases} cached)"))
    } else {
        let message = format!("{shown} does not exist yet (created on first run)");
        Probe::warn(label, message)
    };
    match config_home.filter(|config_home| *config_home != home) {
        Some(config_home) => probe.with_detail(format!(
            "config.json: {}",
            config_home.join("config.json").display()
        )),
        None => probe,
    }
}

/// The state `telemetry status` shows.
fn telemetry_probe(status: &crate::telemetry::TelemetryStatus) -> Probe {
    let (state, identity) = match (status.enabled, status.installation_id_present) {
        (true, true) => ("enabled", "install-id present"),
        (true, false) => ("enabled", "install-id not yet generated"),
        (false, _) => ("disabled", "installation ID retained"),
    };
    let message = format!("{state} via {} ({identity})", status.source);
    Probe::ok("telemetry", message)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// `1 window`, `2 windows`.
fn count(count: usize, noun: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{s}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_renders_as_tagged_text_and_as_json() {
        let mut report = Report::default();
        report.push(Probe::ok("a", "alpha"));
        report.push(Probe::warn("b", "bravo").with_detail("two\nlines"));
        assert!(!report.has_errors(), "a warning does not fail doctor");
        report.push(Probe::err("c", "charlie").with_data(serde_json::json!({ "n": 1 })));
        assert_eq!(
            report.to_text(),
            "[ok  ] a: alpha\n[warn] b: bravo\n         two\n         lines\n[err ] c: charlie\n"
        );
        let json = report.to_json();
        assert_eq!(json["ok"], false);
        assert_eq!(
            json["probes"],
            serde_json::json!([
                { "label": "a", "status": "ok", "message": "alpha" },
                { "label": "b", "status": "warn", "message": "bravo", "detail": "two\nlines" },
                { "label": "c", "status": "err", "message": "charlie", "data": { "n": 1 } },
            ])
        );
    }

    #[test]
    fn home_dir_probe_reports_the_package_home_and_where_config_lives() {
        let package_home = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(package_home.path().join("packages/releases/1.0.0")).unwrap();

        let split = home_dir_probe(Some(package_home.path()), Some(config_home.path()));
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
        let warned = home_dir_probe(Some(&missing), Some(config_home.path()));
        assert_eq!(warned.status, Status::Warn);
        assert_eq!(split.detail, warned.detail);

        let same = home_dir_probe(Some(package_home.path()), Some(package_home.path()));
        assert_eq!(same.detail, None);
    }
}
