// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Other copies of Cua Driver.app that macOS knows about.
//!
//! A Mac can hold several copies of `CuaDriver.app`: an old release in
//! `~/Downloads`, one in the Trash, a benchmark folder. macOS resolves a bundle
//! id, an `open -a CuaDriver` and a System Settings permission row to *one* of
//! the registered copies, not necessarily the installed one. That is how a
//! 0.34.0 copy from the Trash got launched and labelled the permission row
//! "CuaDriver-0.34.0".
//!
//! This module finds those copies (LaunchServices' `lsregister -dump` plus
//! Spotlight's `mdfind`), and `cua-driver doctor --fix` makes LaunchServices
//! forget them with `lsregister -u`. It never deletes a file. The installer does
//! the same in shell (`unregister_other_cua_driver_copies` in
//! `scripts/_install-common.sh`); keep the two algorithms in step.
//!
//! The pure parts take injected inputs so unit tests never touch the real
//! LaunchServices database.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::doctor::Probe;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Versions/A/\
Frameworks/LaunchServices.framework/Versions/A/Support/lsregister";
const MDFIND: &str = "/usr/bin/mdfind";
const SQLITE3: &str = "/usr/bin/sqlite3";
const PLUTIL: &str = "/usr/bin/plutil";

/// How long the (slow) LaunchServices dump may take before we give up on it.
const DUMP_TIMEOUT: Duration = Duration::from_secs(180);
const QUICK_TIMEOUT: Duration = Duration::from_secs(20);

/// macOS system TCC database, where Accessibility (`kTCCServiceAccessibility`)
/// and Screen Recording (`kTCCServiceScreenCapture`) entries live.
pub const SYSTEM_TCC_DB: &str = "/Library/Application Support/com.apple.TCC/TCC.db";
const USER_TCC_DB_REL: &str = "Library/Application Support/com.apple.TCC/TCC.db";
const TCC_UNREADABLE_FDA: &str = "unreadable (requires Full Disk Access)";

/// Run `program args…` and return its stdout when it exits 0 within `timeout`.
pub type Run<'a> = &'a dyn Fn(&str, &[&str], Duration) -> Option<String>;

/// Run `program args…`, returning `Ok(stdout)` when it exits 0 within `timeout`
/// or `Err(reason)` when it fails or times out.
pub type RunResult<'a> = &'a dyn Fn(&str, &[&str], Duration) -> Result<String, String>;

/// One app bundle that is not the installed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCopy {
    pub path: PathBuf,
    pub version: Option<String>,
    /// False when the registration outlived the files (a deleted copy).
    pub exists: bool,
    /// LaunchServices has this copy registered, so macOS can launch it. A copy
    /// that only Spotlight lists is on disk but is not launched by `open -a`.
    pub registered: bool,
}

impl AppCopy {
    pub fn describe(&self) -> String {
        let mut text = self.path.display().to_string();
        match (&self.version, self.exists) {
            (Some(version), true) => text.push_str(&format!(" (version {version})")),
            (None, true) => {}
            (Some(version), false) => text.push_str(&format!(" (version {version}, files gone)")),
            (None, false) => text.push_str(" (files gone)"),
        }
        text
    }
}

/// The result of asking macOS to forget one copy.
#[derive(Debug, Clone)]
pub struct FixOutcome {
    pub copy: AppCopy,
    pub result: Result<(), String>,
}

/// Paths of every bundle in an `lsregister -dump` whose `identifier:` is exactly
/// `bundle_id`. The dump is a series of blocks split by a line of dashes; each
/// block has a `path:` line (with a trailing `(0x…)` record id) and an
/// `identifier:` line.
pub fn parse_lsregister_dump(dump: &str, bundle_id: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut path: Option<String> = None;
    let mut matches = false;
    let mut flush = |path: &mut Option<String>, matches: &mut bool| {
        if let Some(path) = path.take() {
            if *matches {
                found.push(PathBuf::from(path));
            }
        }
        *matches = false;
    };
    for line in dump.lines() {
        if line.starts_with("----------") {
            flush(&mut path, &mut matches);
        } else if let Some(rest) = line.strip_prefix("path:") {
            if rest.starts_with(char::is_whitespace) {
                path = Some(strip_record_id(rest.trim()));
            }
        } else if let Some(rest) = line.strip_prefix("identifier:") {
            if rest.starts_with(char::is_whitespace) {
                matches = rest.trim() == bundle_id;
            }
        }
    }
    flush(&mut path, &mut matches);
    found
}

/// `/Applications/CuaDriver.app (0x10268)` -> `/Applications/CuaDriver.app`.
fn strip_record_id(text: &str) -> String {
    match text.rfind(" (0x") {
        Some(index) if text.ends_with(')') => text[..index].to_owned(),
        _ => text.to_owned(),
    }
}

/// The copies that are not `active`, from every `(path, registered)` pair macOS
/// reported. A path reported both ways counts as registered.
pub fn other_copies(
    active: &Path,
    reported: impl IntoIterator<Item = (PathBuf, bool)>,
    version_of: impl Fn(&Path) -> Option<String>,
) -> Vec<AppCopy> {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let active_real = canonical(active);
    let mut copies: Vec<AppCopy> = Vec::new();
    for (path, registered) in reported {
        if path == active || canonical(&path) == active_real {
            continue;
        }
        if let Some(seen) = copies.iter_mut().find(|copy| copy.path == path) {
            seen.registered |= registered;
            continue;
        }
        let exists = path.is_dir();
        let version = if exists { version_of(&path) } else { None };
        copies.push(AppCopy {
            path,
            version,
            exists,
            registered,
        });
    }
    copies.sort_by(|a, b| a.path.cmp(&b.path));
    copies
}

/// Every other bundle with `bundle_id` that LaunchServices (`lsregister -dump`)
/// or Spotlight (`mdfind`) knows. If the LaunchServices dump is unavailable the
/// Spotlight hits are treated as registered, so the doctor errs on the side of
/// warning.
pub fn discover(active: &Path, bundle_id: &str, run: Run) -> Vec<AppCopy> {
    let mut reported: Vec<(PathBuf, bool)> = Vec::new();
    let dump = run(LSREGISTER, &["-dump"], DUMP_TIMEOUT);
    let dump_available = dump.is_some();
    if let Some(dump) = dump {
        reported.extend(
            parse_lsregister_dump(&dump, bundle_id)
                .into_iter()
                .map(|path| (path, true)),
        );
    }
    let query = format!("kMDItemCFBundleIdentifier == '{bundle_id}'");
    if let Some(found) = run(MDFIND, &[&query], QUICK_TIMEOUT) {
        reported.extend(
            found
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| (PathBuf::from(line), !dump_available)),
        );
    }
    other_copies(active, reported, |bundle| bundle_version_of(bundle, run))
}

pub fn bundle_version_of(bundle: &Path, run: Run) -> Option<String> {
    let plist = bundle.join("Contents/Info.plist");
    let plist = plist.to_str()?;
    let out = run(
        PLUTIL,
        &[
            "-extract",
            "CFBundleShortVersionString",
            "raw",
            "-o",
            "-",
            plist,
        ],
        QUICK_TIMEOUT,
    )?;
    let version = out.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

/// Make LaunchServices forget every copy. Files are never touched.
pub fn unregister(copies: &[AppCopy], run: Run) -> Vec<FixOutcome> {
    copies
        .iter()
        .map(|copy| {
            let path = copy.path.to_string_lossy().into_owned();
            let result = match run(LSREGISTER, &["-u", &path], QUICK_TIMEOUT) {
                Some(_) => Ok(()),
                None => Err(format!("`lsregister -u {path}` failed")),
            };
            FixOutcome {
                copy: copy.clone(),
                result,
            }
        })
        .collect()
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        "copy"
    } else {
        "copies"
    }
}

/// The doctor probe for duplicate copies.
///
/// `fixed` is `None` for a plain `doctor` run and the outcomes of `--fix`
/// otherwise; `remaining` is what macOS still reports after the fix.
pub fn duplicate_probe(
    active: &Path,
    app_name: &str,
    copies: &[AppCopy],
    indexed_only: &[AppCopy],
    fixed: Option<(&[FixOutcome], &[AppCopy])>,
) -> Probe {
    let label = "duplicate copies";
    if copies.is_empty() {
        let probe = Probe::ok(
            label,
            format!("only {} is registered with macOS", active.display()),
        );
        if indexed_only.is_empty() {
            return probe;
        }
        // On disk and listed by Spotlight, but not registered: `open -a` does not
        // launch them. Say so without nagging.
        return probe.with_detail(format!(
            "Spotlight also lists {} {} on disk that macOS does not launch:\n{}\n\
             Delete {} when you no longer need {}.",
            indexed_only.len(),
            plural(indexed_only.len()),
            indexed_only
                .iter()
                .map(|copy| format!("- {}", copy.describe()))
                .collect::<Vec<_>>()
                .join("\n"),
            if indexed_only.len() == 1 {
                "it"
            } else {
                "them"
            },
            if indexed_only.len() == 1 {
                "it"
            } else {
                "them"
            },
        ));
    }
    let list = |copies: &mut dyn Iterator<Item = &AppCopy>| {
        copies
            .map(|copy| format!("- {}", copy.describe()))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let Some((outcomes, remaining)) = fixed else {
        return Probe::warn(
            label,
            format!(
                "{} other {} of {app_name} known to macOS; it can open or label permissions \
                 with one of them instead of {}",
                copies.len(),
                plural(copies.len()),
                active.display()
            ),
        )
        .with_detail(format!(
            "{}\nRun `cua-driver doctor --fix` to make macOS forget them. No files are deleted.",
            list(&mut copies.iter())
        ));
    };

    let failed: Vec<&FixOutcome> = outcomes.iter().filter(|o| o.result.is_err()).collect();
    let done = outcomes.len() - failed.len();
    let mut detail = outcomes
        .iter()
        .map(|outcome| match &outcome.result {
            Ok(()) => format!("unregistered {}", outcome.copy.describe()),
            Err(error) => format!("could not unregister {}: {error}", outcome.copy.describe()),
        })
        .collect::<Vec<_>>()
        .join("\n");
    detail.push_str(
        "\nNo files were deleted; remove the old copies yourself if you do not need them.",
    );
    if !remaining.is_empty() {
        detail.push_str(&format!(
            "\nmacOS still reports {} {} (it re-registers apps it can see in indexed folders). \
             Move or delete:\n{}",
            remaining.len(),
            plural(remaining.len()),
            list(&mut remaining.iter())
        ));
        return Probe::warn(
            label,
            format!(
                "unregistered {done} of {} other {}, but macOS still knows {}",
                outcomes.len(),
                plural(outcomes.len()),
                remaining.len()
            ),
        )
        .with_detail(detail);
    }
    if failed.is_empty() {
        Probe::ok(
            label,
            format!(
                "unregistered {done} other {}; macOS will now only use {}",
                plural(done),
                active.display()
            ),
        )
        .with_detail(detail)
    } else {
        Probe::warn(
            label,
            format!(
                "could not unregister {} of {} copies",
                failed.len(),
                outcomes.len()
            ),
        )
        .with_detail(detail)
    }
}

// ── App bundle layout ─────────────────────────────────────────────────────

/// The doctor probe verifying that `active` (for example
/// `/Applications/CuaDriver.app`) is a real `.app` bundle directory rather than
/// a symlink.
///
/// macOS TCC (especially Screen Recording) and LaunchServices do not reliably
/// attribute symlinked `.app` bundles. `other_copies` canonicalizes paths, so
/// without a direct `symlink_metadata` check a symlinked bundle is invisible.
pub fn app_bundle_probe(active: &Path, cli_name: &str) -> Probe {
    let label = "app bundle";
    let metadata = match std::fs::symlink_metadata(active) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut probe = Probe::ok(label, format!("{} not present", active.display()));
            probe.data = Some(serde_json::json!({
                "path": active.to_string_lossy(),
                "exists": false,
                "is_symlink": false,
            }));
            return probe;
        }
        Err(err) => {
            let mut probe = Probe::warn(
                label,
                format!("could not inspect {}: {err}", active.display()),
            );
            probe.data = Some(serde_json::json!({
                "path": active.to_string_lossy(),
                "is_symlink": false,
                "error": err.to_string(),
            }));
            return probe;
        }
    };

    if metadata.file_type().is_symlink() {
        return symlinked_bundle_probe(active, active, cli_name);
    }

    if metadata.file_type().is_dir() {
        let mut probe = Probe::ok(label, format!("{} (bundle directory)", active.display()));
        probe.data = Some(serde_json::json!({
            "path": active.to_string_lossy(),
            "exists": true,
            "is_symlink": false,
        }));
        return probe;
    }

    let mut probe = Probe::warn(
        label,
        format!("{} is not a bundle directory", active.display()),
    )
    .with_detail(format!(
        "macOS requires a real `.app` bundle directory at {path} for reliable TCC permissions \
         (including Screen Recording) and LaunchServices registration.\n\
         Stop the daemon (`{cli_name} stop`), remove {path}, install a real copy of the app \
         bundle there, and restart the daemon.",
        path = active.display(),
    ));
    probe.data = Some(serde_json::json!({
        "path": active.to_string_lossy(),
        "exists": true,
        "is_symlink": false,
        "is_dir": false,
    }));
    probe
}

fn symlinked_bundle_probe(bundle: &Path, install_path: &Path, cli_name: &str) -> Probe {
    let target = std::fs::read_link(bundle).ok();
    let resolved = std::fs::canonicalize(bundle).ok();
    let target_exists = bundle.exists();
    let broken = if target_exists { "" } else { " (broken link)" };
    let message = match &target {
        Some(target) => format!(
            "{} is a symlink -> {}{broken}",
            bundle.display(),
            target.display()
        ),
        None => format!("{} is a symlink{broken}", bundle.display()),
    };
    let mut detail = String::new();
    if let Some(resolved) = &resolved {
        if target.as_deref() != Some(resolved.as_path()) {
            detail.push_str(&format!("resolves to: {}\n", resolved.display()));
        }
    }
    detail.push_str(&format!(
        "macOS TCC Screen Recording does not reliably attribute symlinked `.app` bundles \
         (even when Accessibility appears granted or the app is toggled on in System Settings).\n\
         Replace the symlink with a real copy installed at {install}:\n\
         1. Stop the daemon: `{cli_name} stop`\n\
         2. Remove the symlink (no trailing slash): `rm {bundle}`\n\
         3. Install a real copy of the app bundle at {install}\n\
         4. Re-grant Screen Recording if needed, then restart the daemon (`{cli_name} stop`, \
         then `{cli_name} permissions status`)",
        bundle = bundle.display(),
        install = install_path.display(),
    ));
    let mut probe = Probe::warn("app bundle", message).with_detail(detail);
    probe.data = Some(serde_json::json!({
        "path": bundle.to_string_lossy(),
        "install_path": install_path.to_string_lossy(),
        "is_symlink": true,
        "target": target.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "resolved": resolved.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "exists": target_exists,
    }));
    probe
}

/// If `executable` has the shape `<bundle>/Contents/MacOS/<binary>` where
/// `<bundle>` is named `{app_name}.app` (without resolving symlinks), return
/// `<bundle>`.
pub fn enclosing_app_bundle(executable: &Path, app_name: &str) -> Option<PathBuf> {
    let macos_dir = executable.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let expected = format!("{app_name}.app");
    (bundle_dir.file_name()?.to_str()? == expected).then(|| bundle_dir.to_owned())
}

/// Probes for the installed app bundle at `active`, plus the active running
/// bundle if invoked through a different `{app_name}.app` path that is itself a
/// symlink.
pub fn app_bundle_probes(
    active: &Path,
    running_executable: Option<&Path>,
    app_name: &str,
    cli_name: &str,
) -> Vec<Probe> {
    let mut probes = vec![app_bundle_probe(active, cli_name)];
    if let Some(running_bundle) =
        running_executable.and_then(|exe| enclosing_app_bundle(exe, app_name))
    {
        if running_bundle != active
            && std::fs::symlink_metadata(&running_bundle)
                .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            probes.push(symlinked_bundle_probe(&running_bundle, active, cli_name));
        }
    }
    probes
}

// ── Permission rows ───────────────────────────────────────────────────────

const TCC_QUERY: &str = "SELECT service, client, client_type FROM access \
                         WHERE client = 'com.trycua.driver' \
                         OR client = 'com.trycua.driver.local' \
                         OR client LIKE '%cua-driver%' \
                         OR client LIKE '%CuaDriver%';";

/// One row of the TCC `access` table that mentions Cua Driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TccRow {
    pub service: String,
    pub client: String,
    /// 0 = bundle identifier, 1 = absolute path of an executable.
    pub client_type: i64,
}

/// Which macOS TCC database a check inspected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TccScope {
    /// `/Library/Application Support/com.apple.TCC/TCC.db` (Accessibility and
    /// Screen Recording).
    System,
    /// `~/Library/Application Support/com.apple.TCC/TCC.db` (per-user grants
    /// such as Automation).
    User,
}

impl TccScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

/// Outcome of reading one TCC SQLite database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TccDbOutcome {
    Rows(Vec<TccRow>),
    Missing,
    /// macOS denied access (`EACCES`, `EPERM`, or SQLite authorization denied),
    /// typically because the invoking app lacks Full Disk Access.
    PermissionDenied,
    Error(String),
}

/// Result of inspecting one TCC database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TccDbCheck {
    pub scope: TccScope,
    pub path: PathBuf,
    pub outcome: TccDbOutcome,
}

impl TccDbCheck {
    fn status_str(&self) -> &'static str {
        match &self.outcome {
            TccDbOutcome::Rows(_) => "ok",
            TccDbOutcome::Missing => "missing",
            TccDbOutcome::PermissionDenied => "unreadable",
            TccDbOutcome::Error(_) => "error",
        }
    }

    fn is_unchecked(&self) -> bool {
        match &self.outcome {
            TccDbOutcome::Rows(_) => false,
            TccDbOutcome::Missing => self.scope == TccScope::System,
            TccDbOutcome::PermissionDenied | TccDbOutcome::Error(_) => true,
        }
    }
}

fn is_permission_denied_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("authorization denied")
        || lower.contains("operation not permitted")
        || lower.contains("permission denied")
}

/// Read Cua Driver rows from a single TCC database at `db` without creating or
/// modifying the file.
pub fn read_tcc_db(scope: TccScope, db: &Path, run: RunResult) -> TccDbCheck {
    let outcome = match std::fs::File::open(db) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => TccDbOutcome::Missing,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            TccDbOutcome::PermissionDenied
        }
        Err(err) => TccDbOutcome::Error(err.to_string()),
        Ok(_) => {
            let db_text = db.to_string_lossy().into_owned();
            match run(
                SQLITE3,
                &[
                    "-readonly",
                    "-cmd",
                    ".timeout 5000",
                    "-separator",
                    "|",
                    &db_text,
                    TCC_QUERY,
                ],
                QUICK_TIMEOUT,
            ) {
                Ok(out) => TccDbOutcome::Rows(parse_tcc_rows(&out)),
                Err(err) if is_permission_denied_message(&err) => TccDbOutcome::PermissionDenied,
                Err(err) => TccDbOutcome::Error(err),
            }
        }
    };
    TccDbCheck {
        scope,
        path: db.to_owned(),
        outcome,
    }
}

/// Read the system TCC database (where Accessibility and Screen Recording live)
/// alongside the per-user TCC database.
pub fn read_tcc_databases(home: Option<&Path>, run: RunResult) -> Vec<TccDbCheck> {
    let user_db = home.map(|home| home.join(USER_TCC_DB_REL));
    let mut checks = read_tcc_databases_at(Path::new(SYSTEM_TCC_DB), user_db.as_deref(), run);
    if home.is_none() {
        checks.push(TccDbCheck {
            scope: TccScope::User,
            path: PathBuf::from(format!("~/{USER_TCC_DB_REL}")),
            outcome: TccDbOutcome::Error("HOME is not set".to_owned()),
        });
    }
    checks
}

/// Read explicit system and optional user TCC database paths.
pub fn read_tcc_databases_at(
    system_db: &Path,
    user_db: Option<&Path>,
    run: RunResult,
) -> Vec<TccDbCheck> {
    let mut checks = vec![read_tcc_db(TccScope::System, system_db, run)];
    if let Some(user_db) = user_db {
        checks.push(read_tcc_db(TccScope::User, user_db, run));
    }
    checks
}

pub fn parse_tcc_rows(output: &str) -> Vec<TccRow> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '|');
            let service = parts.next()?.to_owned();
            let client = parts.next()?.to_owned();
            let client_type = parts.next()?.trim().parse().ok()?;
            Some(TccRow {
                service,
                client,
                client_type,
            })
        })
        .collect()
}

fn service_name(service: &str) -> &str {
    match service {
        "kTCCServiceAccessibility" => "Accessibility",
        "kTCCServiceScreenCapture" => "Screen Recording",
        other => other,
    }
}

fn describe_tcc_db(check: &TccDbCheck) -> String {
    let scope = check.scope.as_str();
    let path = check.path.display();
    match &check.outcome {
        TccDbOutcome::Rows(rows) => format!(
            "{scope} TCC database ({path}): checked ({} matching row{}, no stale path rows)",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        ),
        TccDbOutcome::Missing => format!("{scope} TCC database ({path}): not found"),
        TccDbOutcome::PermissionDenied => {
            format!("{scope} TCC database ({path}): {TCC_UNREADABLE_FDA}")
        }
        TccDbOutcome::Error(err) => {
            format!("{scope} TCC database ({path}): could not be read ({err})")
        }
    }
}

fn tcc_probe_data(checks: &[TccDbCheck], stale: &[(&TccDbCheck, &TccRow)]) -> serde_json::Value {
    let databases: Vec<serde_json::Value> = checks
        .iter()
        .map(|check| {
            let mut entry = serde_json::json!({
                "scope": check.scope.as_str(),
                "path": check.path.to_string_lossy(),
                "status": check.status_str(),
            });
            if let Some(obj) = entry.as_object_mut() {
                match &check.outcome {
                    TccDbOutcome::Rows(rows) => {
                        let db_stale = stale
                            .iter()
                            .filter(|(candidate, _)| std::ptr::eq(*candidate, check))
                            .count();
                        obj.insert("matching_rows".into(), rows.len().into());
                        obj.insert("stale_rows".into(), db_stale.into());
                    }
                    TccDbOutcome::Error(err) => {
                        obj.insert("error".into(), err.clone().into());
                    }
                    TccDbOutcome::Missing | TccDbOutcome::PermissionDenied => {}
                }
            }
            entry
        })
        .collect();
    serde_json::json!({
        "databases": databases,
        "stale_count": stale.len(),
    })
}

const REMOVE_ROWS_HELP: &str = "To remove one stale row: System Settings > Privacy & Security > \
Accessibility (and Screen & System Audio Recording), select the extra Cua Driver entry and click \
the minus button.\nTo clear every Cua Driver row and start over: `tccutil reset Accessibility \
com.trycua.driver`, `tccutil reset ScreenCapture com.trycua.driver`, then \
`cua-driver permissions grant`.";

/// The doctor probe for permission rows tied to a different path or version.
///
/// Rows keyed by bundle id follow whichever copy macOS resolves; rows keyed by
/// an absolute path belong to that exact executable. A path row that is not the
/// installed executable is stale.
///
/// Because Accessibility and Screen Recording live in the system TCC database
/// (`/Library/Application Support/com.apple.TCC/TCC.db`), an unreadable or
/// missing system database is reported explicitly as not checked rather than
/// claiming no rows exist.
pub fn permission_row_probe(
    active_executable: &Path,
    checks: &[TccDbCheck],
    version_of: impl Fn(&Path) -> Option<String>,
) -> Probe {
    let label = "permission rows";
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let active_real = canonical(active_executable);
    let mut stale: Vec<(&TccDbCheck, &TccRow)> = Vec::new();
    for check in checks {
        if let TccDbOutcome::Rows(rows) = &check.outcome {
            for row in rows {
                if row.client_type == 1 {
                    let path = Path::new(&row.client);
                    if path != active_executable && canonical(path) != active_real {
                        stale.push((check, row));
                    }
                }
            }
        }
    }
    let data = tcc_probe_data(checks, &stale);
    let system = checks.iter().find(|check| check.scope == TccScope::System);
    let system_checked = matches!(
        system.map(|check| &check.outcome),
        Some(TccDbOutcome::Rows(_))
    );
    let unchecked: Vec<&TccDbCheck> = checks.iter().filter(|check| check.is_unchecked()).collect();

    if !stale.is_empty() {
        let mut lines: Vec<String> = stale
            .iter()
            .map(|(check, row)| {
                let path = Path::new(&row.client);
                let bundle = row
                    .client
                    .split_once("/Contents/MacOS/")
                    .map(|(bundle, _)| PathBuf::from(bundle));
                let version = bundle.as_deref().and_then(&version_of);
                let state = match (version, path.exists()) {
                    (Some(version), true) => format!("version {version}"),
                    (None, true) => "other copy".to_owned(),
                    (Some(version), false) => format!("version {version}, files gone"),
                    (None, false) => "files gone".to_owned(),
                };
                format!(
                    "- {}: {} ({state}) [{}]",
                    service_name(&row.service),
                    row.client,
                    check.scope.as_str()
                )
            })
            .collect();
        for check in &unchecked {
            lines.push(format!("Note: {}", describe_tcc_db(check)));
        }
        let mut probe = Probe::warn(
            label,
            format!(
                "{} permission row{} belong{} to a different Cua Driver path or version than {}",
                stale.len(),
                if stale.len() == 1 { "" } else { "s" },
                if stale.len() == 1 { "s" } else { "" },
                active_executable.display()
            ),
        )
        .with_detail(format!("{}\n{REMOVE_ROWS_HELP}", lines.join("\n")));
        probe.data = Some(data);
        return probe;
    }

    if system.is_none() && unchecked.is_empty() {
        let mut probe = Probe::ok(label, "not checked: system TCC database was not inspected");
        probe.data = Some(data);
        return probe;
    }

    if unchecked.is_empty() {
        let mut probe = Probe::ok(label, "none tied to another path or version");
        probe.data = Some(data);
        return probe;
    }

    let message = match unchecked.as_slice() {
        [only] => match (only.scope, &only.outcome) {
            (TccScope::System, TccDbOutcome::PermissionDenied) => format!(
                "not checked: system TCC database ({}) is {TCC_UNREADABLE_FDA}",
                only.path.display()
            ),
            (TccScope::System, TccDbOutcome::Missing) => format!(
                "not checked: system TCC database ({}) not found",
                only.path.display()
            ),
            (TccScope::System, TccDbOutcome::Error(err)) => format!(
                "not checked: system TCC database ({}) could not be read ({err})",
                only.path.display()
            ),
            (TccScope::User, TccDbOutcome::PermissionDenied) if system_checked => format!(
                "not fully checked: system TCC database has no stale rows; user TCC database ({}) is {TCC_UNREADABLE_FDA}",
                only.path.display()
            ),
            (TccScope::User, TccDbOutcome::Error(err)) if system_checked => format!(
                "not fully checked: system TCC database has no stale rows; user TCC database ({}) could not be read ({err})",
                only.path.display()
            ),
            _ => format!("not checked: {}", describe_tcc_db(only)),
        },
        many if many
            .iter()
            .all(|check| check.outcome == TccDbOutcome::PermissionDenied) =>
        {
            format!("not checked: system and user TCC databases are {TCC_UNREADABLE_FDA}")
        }
        many => {
            let joined = many
                .iter()
                .map(|check| describe_tcc_db(check))
                .collect::<Vec<_>>()
                .join("; ");
            format!("not checked: {joined}")
        }
    };

    let mut detail_lines: Vec<String> = checks.iter().map(describe_tcc_db).collect();
    if !system_checked {
        detail_lines.push(
            "Accessibility and Screen Recording grants live in the system TCC database, \
             so they could not be verified."
                .to_owned(),
        );
    }
    let mut probe = Probe::ok(label, message).with_detail(detail_lines.join("\n"));
    probe.data = Some(data);
    probe
}

// ── Process runner ────────────────────────────────────────────────────────

/// Run a program, returning stdout when it exits 0 within `timeout`, or a
/// concise error reason (stderr when available).
pub fn run_program_result(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to start {program}: {err}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("missing stdout pipe for {program}"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("missing stderr pipe for {program}"))?;
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("{program} timed out after {}s", timeout.as_secs()));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("failed waiting for {program}: {err}"));
            }
        }
    };
    let out_bytes = out_reader.join().unwrap_or_default();
    let err_bytes = err_reader.join().unwrap_or_default();
    let status = status?;
    if status.success() {
        Ok(String::from_utf8_lossy(&out_bytes).into_owned())
    } else {
        let stderr_text = String::from_utf8_lossy(&err_bytes).trim().to_owned();
        if !stderr_text.is_empty() {
            Err(stderr_text)
        } else if let Some(code) = status.code() {
            Err(format!("{program} exited with status {code}"))
        } else {
            Err(format!("{program} terminated by signal"))
        }
    }
}

/// Run a program, returning stdout when it exits 0 within `timeout`.
pub fn run_program(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    run_program_result(program, args, timeout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;

    const DUMP: &str = "\
--------------------------------------------------------------------------------
bundle id:                  Cua Driver (0xf0ac)
path:                       /Applications/CuaDriver.app (0x10268)
name:                       Cua Driver
identifier:                 com.trycua.driver
version:                    0.36 ({length = 32, bytes = 0x00})
infoDictionary:             14 values (144140 (0x2330c))
                            {
                                CFBundleIdentifier = \"com.trycua.driver\";
                            }
--------------------------------------------------------------------------------
bundle id:                  CuaDriver-0.34.0 (0x1)
path:                       /Users/me/.Trash/Old Apps/CuaDriver.app (0x2)
identifier:                 com.trycua.driver
--------------------------------------------------------------------------------
bundle id:                  Cua Driver Local (0x3)
path:                       /Applications/CuaDriverLocal.app (0x4)
identifier:                 com.trycua.driver.local
--------------------------------------------------------------------------------
bundle id:                  Other (0x5)
path:                       /tmp/bench/CuaDriver.app (0x6)
identifier:                 com.trycua.driver
--------------------------------------------------------------------------------
";

    #[test]
    fn dump_parser_returns_every_bundle_with_the_exact_identifier() {
        assert_eq!(
            parse_lsregister_dump(DUMP, "com.trycua.driver"),
            [
                PathBuf::from("/Applications/CuaDriver.app"),
                PathBuf::from("/Users/me/.Trash/Old Apps/CuaDriver.app"),
                PathBuf::from("/tmp/bench/CuaDriver.app"),
            ],
            "the local product (com.trycua.driver.local) must not match, \
             and a path with spaces and its (0x..) record id parse cleanly"
        );
        assert_eq!(
            parse_lsregister_dump(DUMP, "com.trycua.driver.local"),
            [PathBuf::from("/Applications/CuaDriverLocal.app")]
        );
    }

    #[test]
    fn a_second_bundle_at_another_path_is_found_and_the_installed_one_is_not() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let old = root.path().join("Downloads/CuaDriver.app");
        let gone = root.path().join(".Trash/CuaDriver.app");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        let alias = root.path().join("alias.app");
        std::os::unix::fs::symlink(&active, &alias).unwrap();

        let copies = other_copies(
            &active,
            [
                (active.clone(), true),
                (old.clone(), false),
                (old.clone(), true),
                (gone.clone(), true),
                (alias, true),
            ],
            |path| (path == old).then(|| "0.34.0".to_owned()),
        );

        assert_eq!(
            copies,
            [
                AppCopy {
                    path: gone,
                    version: None,
                    exists: false,
                    registered: true
                },
                AppCopy {
                    path: old,
                    version: Some("0.34.0".to_owned()),
                    exists: true,
                    registered: true
                },
            ]
        );
    }

    #[test]
    fn discover_merges_launchservices_and_spotlight_and_reads_versions() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let old = root.path().join("tmp/CuaDriver.app");
        let indexed = root.path().join("images/CuaDriver.app");
        for dir in [&active, &old, &indexed] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let dump = format!(
            "{sep}\npath:   {} (0x1)\nidentifier:   com.trycua.driver\n\
             {sep}\npath:   {} (0x2)\nidentifier:   com.trycua.driver\n",
            active.display(),
            old.display(),
            sep = "-".repeat(40)
        );
        let spotlight = format!("{}\n{}\n\n", active.display(), indexed.display());
        let run = move |program: &str, args: &[&str], _: Duration| -> Option<String> {
            match (program, args.first().copied()) {
                (LSREGISTER, Some("-dump")) => Some(dump.clone()),
                (MDFIND, _) => Some(spotlight.clone()),
                (PLUTIL, _) => Some("0.36.0\n".to_owned()),
                _ => None,
            }
        };

        let copies = discover(&active, "com.trycua.driver", &run);

        let paths: Vec<_> = copies.iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, [indexed.clone(), old.clone()]);
        assert!(copies
            .iter()
            .all(|c| c.version.as_deref() == Some("0.36.0")));
        // Only LaunchServices' own dump makes a copy launchable; Spotlight alone
        // just means the files exist.
        let registered: Vec<_> = copies.iter().map(|c| c.registered).collect();
        assert_eq!(registered, [false, true]);
    }

    #[test]
    fn without_a_launchservices_dump_spotlight_hits_count_as_registered() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let found = root.path().join("tmp/CuaDriver.app");
        std::fs::create_dir_all(&found).unwrap();
        let spotlight = format!("{}\n", found.display());
        let run = move |program: &str, _: &[&str], _: Duration| -> Option<String> {
            (program == MDFIND).then(|| spotlight.clone())
        };

        let copies = discover(&active, "com.trycua.driver", &run);

        assert_eq!(copies.len(), 1);
        assert!(copies[0].registered, "cannot prove it is unregistered");
    }

    #[test]
    fn copies_only_spotlight_lists_do_not_raise_a_warning() {
        let active = Path::new("/Applications/CuaDriver.app");
        let indexed = [copy("/Users/me/Downloads/CuaDriver.app", Some("0.34.0"))];

        let probe = duplicate_probe(active, "CuaDriver", &[], &indexed, None);

        assert_eq!(probe.status, Status::Ok);
        assert!(probe.message.contains("only /Applications/CuaDriver.app"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains("Spotlight also lists 1 copy on disk that macOS does not launch"));
        assert!(detail.contains("Downloads/CuaDriver.app (version 0.34.0)"));
    }

    #[test]
    fn unregister_uses_lsregister_u_per_copy_and_reports_failures() {
        let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let run = |program: &str, args: &[&str], _: Duration| -> Option<String> {
            let mut call = vec![program.to_owned()];
            call.extend(args.iter().map(|a| (*a).to_owned()));
            calls.borrow_mut().push(call);
            (args.last() != Some(&"/bad/CuaDriver.app")).then(String::new)
        };
        let copies = [
            AppCopy {
                path: "/good/CuaDriver.app".into(),
                version: None,
                exists: true,
                registered: true,
            },
            AppCopy {
                path: "/bad/CuaDriver.app".into(),
                version: None,
                exists: true,
                registered: true,
            },
        ];

        let outcomes = unregister(&copies, &run);

        assert!(outcomes[0].result.is_ok());
        assert!(outcomes[1].result.is_err());
        assert_eq!(
            calls.borrow()[0],
            [LSREGISTER, "-u", "/good/CuaDriver.app"],
            "only registration is removed; nothing deletes a file"
        );
    }

    fn copy(path: &str, version: Option<&str>) -> AppCopy {
        AppCopy {
            path: path.into(),
            version: version.map(str::to_owned),
            exists: true,
            registered: true,
        }
    }

    #[test]
    fn doctor_warns_about_duplicate_copies_and_points_at_fix() {
        let active = Path::new("/Applications/CuaDriver.app");
        let copies = [
            copy("/Users/me/.Trash/CuaDriver.app", Some("0.34.0")),
            copy("/tmp/CuaDriver.app", Some("0.36.0")),
        ];

        let probe = duplicate_probe(active, "CuaDriver", &copies, &[], None);

        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.contains("2 other copies of CuaDriver"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains("/Users/me/.Trash/CuaDriver.app (version 0.34.0)"));
        assert!(detail.contains("cua-driver doctor --fix"));
        assert!(detail.contains("No files are deleted"));
    }

    #[test]
    fn fix_reports_what_it_unregistered_and_what_macos_still_knows() {
        let active = Path::new("/Applications/CuaDriver.app");
        let a = copy("/tmp/a/CuaDriver.app", Some("0.34.0"));
        let b = copy("/tmp/b/CuaDriver.app", None);
        let outcomes = [
            FixOutcome {
                copy: a.clone(),
                result: Ok(()),
            },
            FixOutcome {
                copy: b.clone(),
                result: Ok(()),
            },
        ];

        let clean = duplicate_probe(
            active,
            "CuaDriver",
            &[a.clone(), b.clone()],
            &[],
            Some((&outcomes, &[])),
        );
        assert_eq!(clean.status, Status::Ok);
        assert!(clean.message.contains(
            "unregistered 2 other copies; macOS will now only use /Applications/CuaDriver.app"
        ));
        assert!(clean.detail.unwrap().contains("No files were deleted"));

        let reregistered = duplicate_probe(
            active,
            "CuaDriver",
            &[a.clone(), b.clone()],
            &[],
            Some((&outcomes, std::slice::from_ref(&b))),
        );
        assert_eq!(reregistered.status, Status::Warn);
        assert!(reregistered.message.contains("macOS still knows 1"));
        assert!(reregistered.detail.unwrap().contains("Move or delete"));

        let failed = [FixOutcome {
            copy: a.clone(),
            result: Err("`lsregister -u` failed".to_owned()),
        }];
        let probe = duplicate_probe(active, "CuaDriver", &[a], &[], Some((&failed, &[])));
        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.contains("could not unregister 1 of 1"));
    }

    fn tcc_check(scope: TccScope, path: &str, outcome: TccDbOutcome) -> TccDbCheck {
        TccDbCheck {
            scope,
            path: PathBuf::from(path),
            outcome,
        }
    }

    #[test]
    fn app_bundle_probe_accepts_real_directory_and_absent_path() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("Applications/CuaDriver.app");
        let absent = app_bundle_probe(&missing, "cua-driver");
        assert_eq!(absent.status, Status::Ok);
        assert!(absent.message.contains("not present"));
        assert_eq!(absent.data.as_ref().unwrap()["exists"], false);
        assert_eq!(absent.data.as_ref().unwrap()["is_symlink"], false);

        std::fs::create_dir_all(&missing).unwrap();
        let real = app_bundle_probe(&missing, "cua-driver");
        assert_eq!(real.status, Status::Ok);
        assert!(real.message.contains("(bundle directory)"));
        assert_eq!(real.data.as_ref().unwrap()["exists"], true);
        assert_eq!(real.data.as_ref().unwrap()["is_symlink"], false);
    }

    #[test]
    fn app_bundle_probe_warns_on_symlinked_bundle_with_remediation() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("vendor/CuaDriver.app");
        std::fs::create_dir_all(&target).unwrap();
        let apps = root.path().join("Applications");
        std::fs::create_dir_all(&apps).unwrap();
        let link = apps.join("CuaDriver.app");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let probe = app_bundle_probe(&link, "cua-driver");
        assert_eq!(probe.label, "app bundle");
        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.contains("is a symlink ->"));
        assert!(probe.message.contains(&target.display().to_string()));
        assert!(!probe.message.contains("broken link"));
        let detail = probe.detail.as_deref().unwrap();
        assert!(detail.contains("Screen Recording"));
        assert!(detail.contains("`cua-driver stop`"));
        assert!(detail.contains(&format!("`rm {}`", link.display())));
        assert!(detail.contains(&format!(
            "real copy of the app bundle at {}",
            link.display()
        )));
        assert!(detail.contains("restart the daemon"));
        let data = probe.data.as_ref().unwrap();
        assert_eq!(data["is_symlink"], true);
        assert_eq!(data["exists"], true);
        assert_eq!(data["target"], target.to_string_lossy().as_ref());
    }

    #[test]
    fn app_bundle_probe_handles_relative_broken_and_non_directory_bundles() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("opt/CuaDriver.app");
        std::fs::create_dir_all(&real).unwrap();
        let apps = root.path().join("Applications");
        std::fs::create_dir_all(&apps).unwrap();

        let rel_link = apps.join("RelCuaDriver.app");
        std::os::unix::fs::symlink(Path::new("../opt/CuaDriver.app"), &rel_link).unwrap();
        let rel_probe = app_bundle_probe(&rel_link, "cua-driver");
        assert_eq!(rel_probe.status, Status::Warn);
        assert!(rel_probe.message.contains("-> ../opt/CuaDriver.app"));
        let canonical_real = std::fs::canonicalize(&real).unwrap();
        assert!(rel_probe
            .detail
            .as_deref()
            .unwrap()
            .contains(&format!("resolves to: {}", canonical_real.display())));

        let broken_link = apps.join("BrokenCuaDriver.app");
        std::os::unix::fs::symlink(Path::new("../missing/CuaDriver.app"), &broken_link).unwrap();
        let broken_probe = app_bundle_probe(&broken_link, "cua-driver");
        assert_eq!(broken_probe.status, Status::Warn);
        assert!(broken_probe.message.contains("(broken link)"));
        assert_eq!(broken_probe.data.as_ref().unwrap()["exists"], false);
        assert!(broken_probe.data.as_ref().unwrap()["resolved"].is_null());

        let regular_file = apps.join("FileCuaDriver.app");
        std::fs::write(&regular_file, b"not a bundle").unwrap();
        let file_probe = app_bundle_probe(&regular_file, "cua-driver");
        assert_eq!(file_probe.status, Status::Warn);
        assert!(file_probe.message.contains("is not a bundle directory"));
        assert_eq!(file_probe.data.as_ref().unwrap()["is_dir"], false);
    }

    #[test]
    fn app_bundle_probes_flags_separate_symlinked_running_bundle_without_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("Applications");
        let active = apps.join("CuaDriver.app");
        std::fs::create_dir_all(&active).unwrap();

        let alt_real = root.path().join("staged/CuaDriver.app/Contents/MacOS");
        std::fs::create_dir_all(&alt_real).unwrap();
        let alt_link = root.path().join("run/CuaDriver.app");
        std::fs::create_dir_all(alt_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &alt_link).unwrap();
        let running_exe = alt_link.join("Contents/MacOS/cua-driver");

        let probes = app_bundle_probes(&active, Some(&running_exe), "CuaDriver", "cua-driver");
        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].status, Status::Ok);
        assert_eq!(probes[1].status, Status::Warn);
        assert!(probes[1].message.contains(&alt_link.display().to_string()));
        assert!(probes[1]
            .detail
            .as_deref()
            .unwrap()
            .contains(&format!("installed at {}", active.display())));

        // Unrelated embedded host bundle name is ignored.
        let host_link = root.path().join("run/OtherHost.app");
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &host_link).unwrap();
        let host_exe = host_link.join("Contents/MacOS/cua-driver");
        let host_probes = app_bundle_probes(&active, Some(&host_exe), "CuaDriver", "cua-driver");
        assert_eq!(host_probes.len(), 1);
        assert_eq!(host_probes[0].status, Status::Ok);

        // When active itself is the symlink and running_exe is inside it, emit only one probe.
        let self_link = apps.join("CuaDriverLocal.app");
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &self_link).unwrap();
        let self_exe = self_link.join("Contents/MacOS/cua-driver-local");
        let self_probes = app_bundle_probes(
            &self_link,
            Some(&self_exe),
            "CuaDriverLocal",
            "cua-driver-local",
        );
        assert_eq!(self_probes.len(), 1);
        assert_eq!(self_probes[0].status, Status::Warn);
        assert!(self_probes[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("`cua-driver-local stop`"));
    }

    #[test]
    fn permission_rows_tied_to_another_path_are_flagged_with_removal_steps() {
        let active = Path::new("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");
        let rows = parse_tcc_rows(
            "kTCCServiceAccessibility|com.trycua.driver|0\n\
             kTCCServiceAccessibility|/Applications/CuaDriver.app/Contents/MacOS/cua-driver|1\n\
             kTCCServiceScreenCapture|/opt/old/CuaDriver.app/Contents/MacOS/cua-driver|1\n",
        );
        let checks = [
            tcc_check(TccScope::System, SYSTEM_TCC_DB, TccDbOutcome::Rows(rows)),
            tcc_check(TccScope::User, "/tmp/user-tcc.db", TccDbOutcome::Missing),
        ];

        let probe = permission_row_probe(active, &checks, |bundle| {
            bundle
                .ends_with("old/CuaDriver.app")
                .then(|| "0.34.0".to_owned())
        });

        assert_eq!(probe.status, Status::Warn);
        assert!(probe
            .message
            .starts_with("1 permission row belongs to a different"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains(
            "- Screen Recording: /opt/old/CuaDriver.app/Contents/MacOS/cua-driver \
             (version 0.34.0, files gone) [system]"
        ));
        assert!(detail.contains("click the minus button"));
        assert!(detail.contains("tccutil reset Accessibility com.trycua.driver"));
        assert_eq!(probe.data.as_ref().unwrap()["stale_count"], 1);
    }

    #[test]
    fn an_unreadable_system_tcc_database_is_never_reported_as_clean() {
        let active = Path::new("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");
        let checks = [
            tcc_check(
                TccScope::System,
                SYSTEM_TCC_DB,
                TccDbOutcome::PermissionDenied,
            ),
            tcc_check(
                TccScope::User,
                "/tmp/user-tcc.db",
                TccDbOutcome::Rows(vec![]),
            ),
        ];

        let probe = permission_row_probe(active, &checks, |_| None);

        assert_eq!(probe.status, Status::Ok);
        assert!(probe.message.starts_with("not checked:"));
        assert!(probe.message.contains(SYSTEM_TCC_DB));
        assert!(probe
            .message
            .contains("unreadable (requires Full Disk Access)"));
        assert!(!probe.message.contains("none tied to another path"));
        assert!(!probe.message.contains("no TCC entry"));
        let detail = probe.detail.as_deref().unwrap();
        assert!(detail.contains("Accessibility and Screen Recording grants live in the system TCC"));
        assert!(detail.contains("user TCC database (/tmp/user-tcc.db): checked (0 matching rows"));
        assert_eq!(
            probe.data.as_ref().unwrap()["databases"][0]["status"],
            "unreadable"
        );
        assert_eq!(probe.data.as_ref().unwrap()["databases"][1]["status"], "ok");
    }

    #[test]
    fn permission_row_probe_covers_combined_system_and_user_states() {
        let active = Path::new("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");

        // Both unreadable.
        let both_denied = permission_row_probe(
            active,
            &[
                tcc_check(
                    TccScope::System,
                    SYSTEM_TCC_DB,
                    TccDbOutcome::PermissionDenied,
                ),
                tcc_check(
                    TccScope::User,
                    "/tmp/user-tcc.db",
                    TccDbOutcome::PermissionDenied,
                ),
            ],
            |_| None,
        );
        assert_eq!(both_denied.status, Status::Ok);
        assert!(both_denied
            .message
            .contains("system and user TCC databases are unreadable (requires Full Disk Access)"));

        // System clean, user unreadable.
        let user_denied = permission_row_probe(
            active,
            &[
                tcc_check(TccScope::System, SYSTEM_TCC_DB, TccDbOutcome::Rows(vec![])),
                tcc_check(
                    TccScope::User,
                    "/tmp/user-tcc.db",
                    TccDbOutcome::PermissionDenied,
                ),
            ],
            |_| None,
        );
        assert_eq!(user_denied.status, Status::Ok);
        assert!(user_denied.message.starts_with("not fully checked:"));
        assert!(user_denied
            .message
            .contains("unreadable (requires Full Disk Access)"));
        assert!(!user_denied
            .detail
            .as_deref()
            .unwrap()
            .contains("could not be verified"));

        // System missing, user empty -> must not claim clean.
        let sys_missing = permission_row_probe(
            active,
            &[
                tcc_check(TccScope::System, SYSTEM_TCC_DB, TccDbOutcome::Missing),
                tcc_check(
                    TccScope::User,
                    "/tmp/user-tcc.db",
                    TccDbOutcome::Rows(vec![]),
                ),
            ],
            |_| None,
        );
        assert_eq!(sys_missing.status, Status::Ok);
        assert!(sys_missing.message.contains("not checked:"));
        assert!(sys_missing.message.contains("not found"));

        // System clean, user missing -> clean (user TCC DB is optional on macOS).
        let user_missing = permission_row_probe(
            active,
            &[
                tcc_check(TccScope::System, SYSTEM_TCC_DB, TccDbOutcome::Rows(vec![])),
                tcc_check(TccScope::User, "/tmp/user-tcc.db", TccDbOutcome::Missing),
            ],
            |_| None,
        );
        assert_eq!(user_missing.status, Status::Ok);
        assert_eq!(user_missing.message, "none tied to another path or version");

        // System unreadable while user has a stale row -> warn AND note system DB was unreadable.
        let user_stale = parse_tcc_rows(
            "kTCCServiceAppleEvents|/opt/old/CuaDriver.app/Contents/MacOS/cua-driver|1\n",
        );
        let mixed = permission_row_probe(
            active,
            &[
                tcc_check(
                    TccScope::System,
                    SYSTEM_TCC_DB,
                    TccDbOutcome::PermissionDenied,
                ),
                tcc_check(
                    TccScope::User,
                    "/tmp/user-tcc.db",
                    TccDbOutcome::Rows(user_stale),
                ),
            ],
            |_| None,
        );
        assert_eq!(mixed.status, Status::Warn);
        let detail = mixed.detail.as_deref().unwrap();
        assert!(detail.contains("[user]"));
        assert!(detail.contains("Note: system TCC database"));
        assert!(detail.contains("unreadable (requires Full Disk Access)"));

        // Empty slice / no system DB check -> must not claim clean.
        let empty = permission_row_probe(active, &[], |_| None);
        assert_eq!(empty.status, Status::Ok);
        assert!(empty.message.contains("not checked:"));
    }

    #[test]
    fn read_tcc_db_checks_system_path_first_uses_readonly_and_classifies_errors() {
        assert_eq!(
            SYSTEM_TCC_DB,
            "/Library/Application Support/com.apple.TCC/TCC.db"
        );
        let root = tempfile::tempdir().unwrap();
        let sys_db = root.path().join("system-tcc.db");
        let usr_db = root.path().join("user-tcc.db");
        let missing_db = root.path().join("missing-tcc.db");
        std::fs::write(&sys_db, b"").unwrap();
        std::fs::write(&usr_db, b"").unwrap();

        let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let run = |program: &str, args: &[&str], _: Duration| -> Result<String, String> {
            let mut call = vec![program.to_owned()];
            call.extend(args.iter().map(|arg| (*arg).to_owned()));
            calls.borrow_mut().push(call);
            let db_arg = args[args.len() - 2];
            if db_arg == sys_db.to_string_lossy() {
                Ok("kTCCServiceScreenCapture|com.trycua.driver|0\n".to_owned())
            } else {
                Err("Error: unable to open database: authorization denied".to_owned())
            }
        };

        let checks = read_tcc_databases_at(&sys_db, Some(&usr_db), &run);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].scope, TccScope::System);
        assert_eq!(
            checks[0].outcome,
            TccDbOutcome::Rows(vec![TccRow {
                service: "kTCCServiceScreenCapture".to_owned(),
                client: "com.trycua.driver".to_owned(),
                client_type: 0,
            }])
        );
        assert_eq!(checks[1].scope, TccScope::User);
        assert_eq!(checks[1].outcome, TccDbOutcome::PermissionDenied);

        // Drop the immutable borrow before calling `run` again (for example,
        // `read_tcc_databases(None, &run)` on hosts where `SYSTEM_TCC_DB` is readable).
        {
            let recorded = calls.borrow();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0][0], SQLITE3);
            assert!(recorded[0].contains(&"-readonly".to_owned()));
            assert_eq!(recorded[0][recorded[0].len() - 2], sys_db.to_string_lossy());
            assert_eq!(recorded[1][recorded[1].len() - 2], usr_db.to_string_lossy());
        }

        // Missing DB does not invoke sqlite3 and does not create a file.
        let missing = read_tcc_db(TccScope::User, &missing_db, &run);
        assert_eq!(missing.outcome, TccDbOutcome::Missing);
        assert!(!missing_db.exists());
        assert_eq!(calls.borrow().len(), 2);

        // Operation not permitted maps to PermissionDenied; other errors stay Error.
        let eperm_run = |_: &str, _: &[&str], _: Duration| -> Result<String, String> {
            Err("Error: Operation not permitted".to_owned())
        };
        assert_eq!(
            read_tcc_db(TccScope::System, &sys_db, &eperm_run).outcome,
            TccDbOutcome::PermissionDenied
        );
        let locked_run = |_: &str, _: &[&str], _: Duration| -> Result<String, String> {
            Err("Error: database is locked".to_owned())
        };
        assert_eq!(
            read_tcc_db(TccScope::System, &sys_db, &locked_run).outcome,
            TccDbOutcome::Error("Error: database is locked".to_owned())
        );

        // Re-invoking `run` after checking `recorded` exercises `calls.borrow_mut()`
        // unconditionally, even on hosts where `SYSTEM_TCC_DB` cannot be opened.
        let system_only = read_tcc_databases_at(&sys_db, None, &run);
        assert_eq!(system_only.len(), 1);
        assert_eq!(system_only[0].scope, TccScope::System);
        assert_eq!(calls.borrow().len(), 3);

        // Unset HOME still records the system DB check and an explicit HOME-unset user check.
        let no_home = read_tcc_databases(None, &run);
        assert_eq!(no_home.len(), 2);
        assert_eq!(no_home[0].scope, TccScope::System);
        assert_eq!(no_home[0].path, Path::new(SYSTEM_TCC_DB));
        assert_eq!(no_home[1].scope, TccScope::User);
        assert_eq!(
            no_home[1].outcome,
            TccDbOutcome::Error("HOME is not set".to_owned())
        );
        let recorded = calls.borrow();
        if let Some(call) = recorded.get(3) {
            assert_eq!(call[0], SQLITE3);
            assert!(call.contains(&"-readonly".to_owned()));
            assert_eq!(call[call.len() - 2], SYSTEM_TCC_DB);
        }
    }

    #[test]
    fn read_tcc_db_maps_chmod_000_eacces_to_permission_denied() {
        // Root bypasses POSIX mode-bit checks, so skip only under uid 0.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let locked_db = root.path().join("denied-tcc.db");
        std::fs::write(&locked_db, b"").unwrap();
        std::fs::set_permissions(&locked_db, std::fs::Permissions::from_mode(0o000)).unwrap();

        let called = std::cell::Cell::new(false);
        let run = |_: &str, _: &[&str], _: Duration| -> Result<String, String> {
            called.set(true);
            Ok(String::new())
        };

        let check = read_tcc_db(TccScope::System, &locked_db, &run);
        // Restore mode before assertions so tempdir cleanup always succeeds.
        std::fs::set_permissions(&locked_db, std::fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(check.outcome, TccDbOutcome::PermissionDenied);
        assert!(
            !called.get(),
            "EACCES should be caught before spawning sqlite3"
        );
    }

    #[test]
    fn read_tcc_databases_queries_real_sqlite_files_readonly() {
        if !Path::new(SQLITE3).is_file() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let sys_db = root.path().join("system.db");
        let usr_db = root.path().join("user.db");

        let init_sys = "CREATE TABLE access (service TEXT, client TEXT, client_type INTEGER); \
            INSERT INTO access VALUES ('kTCCServiceAccessibility', 'com.trycua.driver', 0); \
            INSERT INTO access VALUES ('kTCCServiceScreenCapture', '/opt/old/CuaDriver.app/Contents/MacOS/cua-driver', 1); \
            INSERT INTO access VALUES ('kTCCServiceScreenCapture', 'com.example.other', 0);";
        let init_usr = "CREATE TABLE access (service TEXT, client TEXT, client_type INTEGER); \
            INSERT INTO access VALUES ('kTCCServiceAppleEvents', '/opt/old/cua-driver', 1);";

        assert!(std::process::Command::new(SQLITE3)
            .args([sys_db.to_str().unwrap(), init_sys])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new(SQLITE3)
            .args([usr_db.to_str().unwrap(), init_usr])
            .status()
            .unwrap()
            .success());

        let checks = read_tcc_databases_at(&sys_db, Some(&usr_db), &run_program_result);
        assert_eq!(
            checks[0].outcome,
            TccDbOutcome::Rows(vec![
                TccRow {
                    service: "kTCCServiceAccessibility".to_owned(),
                    client: "com.trycua.driver".to_owned(),
                    client_type: 0,
                },
                TccRow {
                    service: "kTCCServiceScreenCapture".to_owned(),
                    client: "/opt/old/CuaDriver.app/Contents/MacOS/cua-driver".to_owned(),
                    client_type: 1,
                },
            ])
        );
        assert_eq!(
            checks[1].outcome,
            TccDbOutcome::Rows(vec![TccRow {
                service: "kTCCServiceAppleEvents".to_owned(),
                client: "/opt/old/cua-driver".to_owned(),
                client_type: 1,
            },])
        );

        let probe = permission_row_probe(
            Path::new("/Applications/CuaDriver.app/Contents/MacOS/cua-driver"),
            &checks,
            |_| None,
        );
        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.starts_with("2 permission rows belong"));
        let detail = probe.detail.as_deref().unwrap();
        assert!(detail.contains("[system]"));
        assert!(detail.contains("[user]"));
    }

    #[test]
    fn run_program_returns_stdout_only_for_a_zero_exit_within_the_timeout() {
        // `/bin/sh` is the only absolute path every host has, including the
        // Nix build sandbox, which has no `/bin/echo` or `/usr/bin/false`. Only
        // shell builtins run here, so a missing tool cannot fake a `None`.
        let sh = "/bin/sh";
        let ok = run_program(sh, &["-c", "echo hi"], Duration::from_secs(5));
        assert_eq!(ok.as_deref(), Some("hi\n"));
        assert_eq!(
            run_program(sh, &["-c", "echo hi; exit 1"], Duration::from_secs(5)),
            None
        );
        assert_eq!(
            run_program(
                sh,
                &["-c", "while :; do :; done"],
                Duration::from_millis(100)
            ),
            None
        );
        assert_eq!(
            run_program_result(
                sh,
                &["-c", "echo denied >&2; exit 2"],
                Duration::from_secs(5)
            ),
            Err("denied".to_owned())
        );
        assert!(
            run_program_result(sh, &["-c", "exit 3"], Duration::from_secs(5))
                .unwrap_err()
                .contains("exited with status 3")
        );
        assert!(run_program_result(
            sh,
            &["-c", "while :; do :; done"],
            Duration::from_millis(100)
        )
        .unwrap_err()
        .contains("timed out"));
    }
}
