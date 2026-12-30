// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What cua-spacesd's `TeleportService` drives:
//!
//! - [`Receiver::import_bundle`] imports an app-session [`SessionBundle`]
//!   with the importer named in its header and launches the app through the
//!   injected [`HostEffects`] (tests pass a [`crate::FakeHost`], so no real
//!   app is ever started).
//! - [`IgnoreRules`] evaluates gitignore-syntax patterns (request patterns
//!   and `.gitignore` files that are part of a transfer) for
//!   `ReceiveFiles`.
//! - [`validate_relative_path`] and [`conflict_free_path`] implement the
//!   transfer path rules.
//!
//! [`SessionBundle`]: cua_teleport_bundle::bundle::SessionBundle

use std::io::{Cursor, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cua_teleport_bundle::bundle::{BundleReader, DEFAULT_MAX_TOTAL_BYTES};

use crate::host::{EffectKind, HostCommand, HostEffects};
use crate::ledger::{ImportRecord, LedgerStore};
use crate::{ImportProvider, ImportRegistry, LaunchSpec, Platform};

/// Shared configuration and importer registry.
pub struct Receiver {
    /// App-session importers.
    pub registry: ImportRegistry,
    /// Home directory imports land in.
    pub dest_home: PathBuf,
    /// Total-size guard for bundles.
    pub max_total_bytes: u64,
    /// Where imported apps are launched.
    pub host: Arc<dyn HostEffects>,
}

/// How one import is ledgered.
#[derive(Clone, Copy, Debug)]
pub struct Delivery<'a> {
    /// Where the ledger goes, and the files the import replaces are kept.
    pub ledgers: &'a LedgerStore,
    /// Client-chosen id; a repeated one adds to the earlier import.
    pub import_id: &'a str,
    /// Unix ms after which the import is wiped; 0 = never.
    pub expires_at_ms: u64,
}

/// Outcome of one import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    /// Provider that imported the bundle.
    pub provider_id: String,
    /// Items imported (bundle entry groups).
    pub imported: Vec<String>,
    /// True if the app was launched.
    pub launched: bool,
    /// Launched pid, if any (`open` does not report one).
    pub pid: Option<u32>,
    /// Why the launch did not happen, when it was asked for and failed. A
    /// launch failure is not an import failure, but it is never silent: the
    /// service reports it back to the client.
    pub launch_error: Option<String>,
    /// Non-fatal things the user should know (taken from [`ImportRecord`]).
    pub notices: Vec<String>,
    /// Everything the importer wrote (files, created directories, Keychain
    /// items), for the import ledger.
    pub record: ImportRecord,
}

/// Why an import failed.
#[derive(Debug)]
pub enum ImportError {
    /// Not a valid bundle.
    InvalidBundle(String),
    /// No importer for the bundle's provider id.
    UnknownProvider(String),
    /// The bundle was for a different app than requested.
    AppMismatch {
        /// Requested app id.
        requested: String,
        /// Provider id in the bundle.
        bundle: String,
    },
    /// The provider failed. What it wrote was undone.
    Failed(String),
    /// The import could not be ledgered, so it was undone: a session nobody
    /// can wipe must not stay in the guest.
    NotLedgered(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBundle(e) => write!(f, "invalid bundle: {e}"),
            Self::UnknownProvider(id) => write!(f, "no provider for id {id:?}"),
            Self::AppMismatch { requested, bundle } => write!(
                f,
                "bundle is for provider {bundle:?}, but app {requested:?} was requested"
            ),
            Self::Failed(e) => write!(f, "import failed: {e}"),
            Self::NotLedgered(e) => {
                write!(f, "could not record the import ledger, import undone: {e}")
            }
        }
    }
}

impl std::error::Error for ImportError {}

impl Receiver {
    /// A receiver acting on `host`, importing into `dest_home`.
    pub fn with_host(dest_home: PathBuf, host: Arc<dyn HostEffects>) -> Self {
        Self {
            registry: ImportRegistry::with_builtin_host(host.clone()),
            dest_home,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            host,
        }
    }

    /// Provider ids this guest can import.
    pub fn provider_ids(&self) -> Vec<String> {
        self.registry
            .importers()
            .iter()
            .map(|p| p.id().to_owned())
            .collect()
    }

    /// Imports a bundle. When `app` is non-empty it must name the bundle's
    /// provider. With `launch`, the returned launch spec is spawned detached
    /// through the host (a launch failure is not an import failure). The
    /// bundle is fully verified (header, size limits) before any importer
    /// runs; entries are checksum-verified before each is written. The import
    /// is ledgered in `delivery` before the app is launched; one that fails
    /// is undone, and the files it replaced are put back.
    pub fn import_bundle<R: Read + Seek>(
        &self,
        mut bundle: R,
        app: &str,
        launch: bool,
        delivery: &Delivery<'_>,
    ) -> Result<ImportOutcome, ImportError> {
        let header = BundleReader::open_with_limit(&mut bundle, self.max_total_bytes)
            .map_err(|e| ImportError::InvalidBundle(e.to_string()))?
            .header()
            .clone();
        bundle
            .rewind()
            .map_err(|e| ImportError::InvalidBundle(e.to_string()))?;
        let provider_id = header.provider_id.clone();
        if !app.is_empty() && !app.eq_ignore_ascii_case(&provider_id) {
            return Err(ImportError::AppMismatch {
                requested: app.to_owned(),
                bundle: provider_id,
            });
        }
        let provider = self
            .registry
            .find_by_id(&provider_id)
            .ok_or_else(|| ImportError::UnknownProvider(provider_id.clone()))?;
        let (spec, mut record) = self.deliver(provider, &mut bundle, delivery)?;
        let mut imported: Vec<String> = header
            .entries
            .iter()
            .map(|e| e.rel_path.split('/').next().unwrap_or_default().to_owned())
            .collect();
        imported.sort();
        imported.dedup();
        let (launched, pid, launch_error) = if launch {
            match launch_app(&*self.host, &spec, Platform::current()) {
                Ok(pid) => {
                    eprintln!(
                        "teleport: launched {} ({})",
                        provider_id,
                        pid.map(|p| format!("pid {p}"))
                            .unwrap_or_else(|| "via LaunchServices".into())
                    );
                    (true, pid, None)
                }
                Err(why) => {
                    eprintln!("warning: teleport: could not launch {provider_id}: {why}");
                    (false, None, Some(why))
                }
            }
        } else {
            (false, None, None)
        };
        Ok(ImportOutcome {
            provider_id,
            imported,
            launched,
            pid,
            launch_error,
            notices: std::mem::take(&mut record.notices),
            record,
        })
    }

    /// Imports `bundle` with `provider` and ledgers it, or undoes it.
    fn deliver(
        &self,
        provider: &dyn ImportProvider,
        bundle: &mut dyn Read,
        delivery: &Delivery<'_>,
    ) -> Result<(LaunchSpec, ImportRecord), ImportError> {
        let ledgers = delivery.ledgers;
        let _changes = ledgers.lock();
        // An import that was cut off must not be taken for the user's files.
        for bad in ledgers.recover(&self.dest_home, &*self.host).1 {
            eprintln!(
                "warning: teleport: unfinished import {}: {}",
                bad.path.display(),
                bad.error
            );
        }
        let mut record = ledgers
            .begin(&self.dest_home, delivery.import_id, provider.id())
            .map_err(|e| ImportError::NotLedgered(e.to_string()))?;
        let imported = provider
            .import_recorded(bundle, &self.dest_home, Platform::current(), &mut record)
            .map_err(|e| ImportError::Failed(e.to_string()))
            .and_then(|spec| {
                ledgers
                    .commit(
                        &record,
                        delivery.import_id,
                        provider.id(),
                        delivery.expires_at_ms,
                    )
                    .map_err(|e| ImportError::NotLedgered(e.to_string()))?;
                Ok(spec)
            });
        let failure = match imported {
            Ok(spec) => return Ok((spec, record)),
            Err(failure) => failure,
        };
        let left = match ledgers.roll_back(provider.id(), &record, &self.dest_home, &*self.host) {
            Ok(undone) if undone.complete() => return Err(failure),
            Ok(undone) => {
                let refused = undone.refused.iter();
                let refused = refused.map(|(path, why)| format!("{}: {why}", path.display()));
                undone.errors.iter().cloned().chain(refused).collect()
            }
            // The journal stays, so the next sweep tries again.
            Err(e) => vec![e.to_string()],
        };
        let note = |why: String| {
            format!(
                "{why}; part of the import could not be undone yet: {}",
                left.join("; ")
            )
        };
        Err(match failure {
            ImportError::NotLedgered(why) => ImportError::NotLedgered(note(why)),
            ImportError::Failed(why) => ImportError::Failed(note(why)),
            other => other,
        })
    }

    /// Convenience for in-memory bundles.
    pub fn import_bytes(
        &self,
        bytes: &[u8],
        app: &str,
        launch: bool,
        delivery: &Delivery<'_>,
    ) -> Result<ImportOutcome, ImportError> {
        self.import_bundle(Cursor::new(bytes), app, launch, delivery)
    }
}

/// The `.app` bundle a macOS executable path lives in
/// (`/Applications/Google Chrome.app/Contents/MacOS/Google Chrome` ->
/// `/Applications/Google Chrome.app`), `None` for a bare program.
fn app_bundle_of(program: &str) -> Option<&str> {
    let end = program.find(".app/Contents/MacOS/")? + ".app".len();
    Some(&program[..end])
}

/// The app `spec` opens on macOS, by bundle path or by name (a spec of
/// `open -a <App>`), and the arguments the app itself gets. `None` for a
/// bare program.
fn macos_app(spec: &cua_teleport_bundle::LaunchSpec) -> Option<(&str, &[String])> {
    if let Some(bundle) = app_bundle_of(&spec.program) {
        return Some((bundle, &spec.args));
    }
    match (spec.program.as_str(), spec.args.as_slice()) {
        ("open", [flag, app]) if flag == "-a" => Some((app, &[])),
        _ => None,
    }
}

/// Opens the imported app. On macOS an app is opened through
/// LaunchServices (`open -a <app> --args ...`), in the logged-in GUI
/// session: spacesd normally already runs there (its LaunchAgent is
/// `LimitLoadToSessionType=Aqua`), and when it runs as root the call is moved
/// into the console user's session with `launchctl asuser`. Spawning the
/// bundle's inner executable directly (what this did) starts a Dock-less
/// process that is not registered with LaunchServices. Anything else is
/// spawned detached. Returns the pid when one is known; `Err` carries a
/// user-presentable reason.
pub fn launch_app(
    host: &dyn HostEffects,
    spec: &cua_teleport_bundle::LaunchSpec,
    platform: Platform,
) -> Result<Option<u32>, String> {
    let cwd = spec.cwd.clone().map(PathBuf::from);
    let app = (platform == Platform::MacOS)
        .then(|| macos_app(spec))
        .flatten();
    let (app, app_args) = match app {
        Some(app) => app,
        None => {
            let mut command = HostCommand::new(EffectKind::AppLaunch, spec.program.clone())
                .args(spec.args.clone());
            command.env = spec.env.clone();
            command.cwd = cwd;
            return host
                .spawn(&command)
                .map(Some)
                .map_err(|e| format!("{}: {e}", spec.program));
        }
    };
    let mut open_args: Vec<String> = vec!["-a".into(), app.into()];
    for (k, v) in &spec.env {
        open_args.push("--env".into());
        open_args.push(format!("{k}={v}"));
    }
    if !app_args.is_empty() {
        open_args.push("--args".into());
        open_args.extend(app_args.iter().cloned());
    }
    let mut program = "/usr/bin/open".to_string();
    // Running as root (a LaunchDaemon install): enter the console user's GUI
    // session instead of opening on a session with no windowserver.
    let is_root = host
        .run(&HostCommand::new(EffectKind::ProcessLookup, "/usr/bin/id").arg("-u"))
        .map(|o| o.success && String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false);
    if is_root {
        let uid = host
            .run(
                &HostCommand::new(EffectKind::ProcessLookup, "/usr/bin/stat").args([
                    "-f",
                    "%u",
                    "/dev/console",
                ]),
            )
            .ok()
            .filter(|o| o.success)
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|u| !u.is_empty() && u != "0" && u.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| "no user is logged in to the Space's desktop".to_string())?;
        let mut wrapped = vec![
            "asuser".to_string(),
            uid.clone(),
            "/usr/bin/sudo".into(),
            "-n".into(),
            "-u".into(),
            format!("#{uid}"),
            "/usr/bin/open".into(),
        ];
        wrapped.extend(open_args);
        open_args = wrapped;
        program = "/bin/launchctl".into();
    }
    let mut command = HostCommand::new(EffectKind::AppLaunch, program)
        .args(open_args)
        .timeout(std::time::Duration::from_secs(30));
    command.cwd = cwd;
    match host.run(&command) {
        Ok(out) if out.success => Ok(None),
        Ok(out) => Err(format!(
            "open {app}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("open {app}: {e}")),
    }
}

/// Checks a transfer-relative path: non-empty, `/`-separated, no `..`, not
/// absolute. Returns the normalized path.
pub fn validate_relative_path(relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty() {
        return Err("empty relative path".into());
    }
    if relative.contains('\\') || relative.contains('\0') {
        return Err(format!("{relative:?}: invalid character"));
    }
    let path = Path::new(relative);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "{relative:?}: absolute paths and '..' are not allowed"
                ))
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("{relative:?}: empty path"));
    }
    Ok(out)
}

/// `name (1).ext`, `name (2).ext`, ... — the first path that does not exist.
/// A symlink that leads nowhere is there too: writing to it creates its target.
pub fn conflict_free_path(path: &Path) -> PathBuf {
    let taken = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    if !taken(path) {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for n in 1..10_000 {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    parent.join(format!("{stem} ({}){ext}", uuid_like()))
}

fn uuid_like() -> String {
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

/// gitignore-syntax rules: request-level patterns relative to the transfer
/// root, plus `.gitignore` files at any directory of the transfer.
#[derive(Default)]
pub struct IgnoreRules {
    root: Option<ignore::gitignore::Gitignore>,
    nested: Vec<(PathBuf, ignore::gitignore::Gitignore)>,
}

impl IgnoreRules {
    /// Rules from request patterns (relative to the virtual root).
    pub fn from_patterns(patterns: &[String]) -> Result<Self, String> {
        let mut rules = Self::default();
        if !patterns.is_empty() {
            let mut builder = ignore::gitignore::GitignoreBuilder::new("/");
            for pattern in patterns {
                builder
                    .add_line(None, pattern)
                    .map_err(|e| format!("ignore pattern {pattern:?}: {e}"))?;
            }
            rules.root = Some(builder.build().map_err(|e| e.to_string())?);
        }
        Ok(rules)
    }

    /// Adds the contents of a `.gitignore` located at directory `dir`
    /// (transfer-relative, empty for the root), read as git reads it: a
    /// byte-order mark is not part of the first pattern, and a line that is
    /// not a valid pattern matches nothing. The other lines still count.
    pub fn add_gitignore(&mut self, dir: &Path, contents: &[u8]) -> Result<(), String> {
        let base = Path::new("/").join(dir);
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&base);
        builder.allow_unclosed_class(false);
        let contents = contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(contents);
        // Transferred names are UTF-8, so a line that is not matches none.
        for line in String::from_utf8_lossy(contents).lines() {
            let _ = builder.add_line(None, line);
        }
        let built = builder.build().map_err(|e| e.to_string())?;
        self.nested.push((dir.to_path_buf(), built));
        // Deeper files override shallower ones.
        self.nested.sort_by_key(|(d, _)| d.components().count());
        Ok(())
    }

    /// True if `relative` (or any of its parent directories) is ignored.
    pub fn is_ignored(&self, relative: &Path, is_dir: bool) -> bool {
        let absolute = Path::new("/").join(relative);
        let mut ignored = false;
        if let Some(root) = &self.root {
            let m = root.matched_path_or_any_parents(&absolute, is_dir);
            if m.is_ignore() {
                ignored = true;
            } else if m.is_whitelist() {
                ignored = false;
            }
        }
        for (dir, rules) in &self.nested {
            if !relative.starts_with(dir) {
                continue;
            }
            let m = rules.matched_path_or_any_parents(&absolute, is_dir);
            if m.is_ignore() {
                ignored = true;
            } else if m.is_whitelist() {
                ignored = false;
            }
        }
        ignored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chrome_spec() -> cua_teleport_bundle::LaunchSpec {
        cua_teleport_bundle::LaunchSpec {
            program: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
            args: vec!["--user-data-dir=/h/x".into(), "--no-first-run".into()],
            env: Vec::new(),
            cwd: None,
            restore_windows: Vec::new(),
        }
    }

    #[test]
    fn a_macos_app_opens_through_launch_services() {
        let host = crate::FakeHost::new().with_responder(|c| {
            Ok(crate::host::HostOutput {
                // `id -u` is the desktop user, `open` succeeds.
                success: true,
                stdout: if c.program == "/usr/bin/id" {
                    b"501\n".to_vec()
                } else {
                    vec![]
                },
                stderr: vec![],
            })
        });
        let pid = launch_app(&host, &chrome_spec(), Platform::MacOS).unwrap();
        assert_eq!(pid, None);
        let calls = host.calls_of(EffectKind::AppLaunch);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "/usr/bin/open");
        assert_eq!(
            calls[0].args,
            vec![
                "-a",
                "/Applications/Google Chrome.app",
                "--args",
                "--user-data-dir=/h/x",
                "--no-first-run"
            ]
        );
    }

    #[test]
    fn a_root_spacesd_opens_in_the_console_users_session() {
        let host = crate::FakeHost::new().with_responder(|c| {
            Ok(crate::host::HostOutput {
                success: true,
                stdout: match c.program.as_str() {
                    "/usr/bin/id" => b"0\n".to_vec(),
                    "/usr/bin/stat" => b"501\n".to_vec(),
                    _ => vec![],
                },
                stderr: vec![],
            })
        });
        launch_app(&host, &chrome_spec(), Platform::MacOS).unwrap();
        let call = &host.calls_of(EffectKind::AppLaunch)[0];
        assert_eq!(call.program, "/bin/launchctl");
        assert_eq!(&call.args[..2], ["asuser", "501"]);
        assert!(call.args.contains(&"/usr/bin/open".to_string()));
    }

    #[test]
    fn a_failed_open_is_reported_not_swallowed() {
        let host = crate::FakeHost::new().with_responder(|c| {
            Ok(crate::host::HostOutput {
                success: c.program == "/usr/bin/id",
                stdout: b"501\n".to_vec(),
                stderr: b"Unable to find application".to_vec(),
            })
        });
        let err = launch_app(&host, &chrome_spec(), Platform::MacOS).unwrap_err();
        assert!(err.contains("Unable to find application"), "{err}");
    }

    /// Slack, Steam and others name the app only (`open -a Slack`). They take
    /// the same way: into the console user's session, and a missing app is
    /// an error, not the pid of an `open` that already failed.
    #[test]
    fn an_app_opened_by_name_is_opened_like_a_bundle() {
        let spec = cua_teleport_bundle::layout::steam::launch_spec_for(Platform::MacOS);
        let answering = |uid: &'static str, opened: bool| {
            crate::FakeHost::new().with_responder(move |c| {
                Ok(crate::host::HostOutput {
                    success: opened || c.kind != EffectKind::AppLaunch,
                    stdout: match c.program.as_str() {
                        "/usr/bin/id" => uid.into(),
                        "/usr/bin/stat" => b"501\n".to_vec(),
                        _ => vec![],
                    },
                    stderr: b"Unable to find application".to_vec(),
                })
            })
        };
        let host = answering("501\n", true);
        assert_eq!(launch_app(&host, &spec, Platform::MacOS), Ok(None));
        let call = &host.calls_of(EffectKind::AppLaunch)[0];
        assert_eq!(call.program, "/usr/bin/open");
        assert_eq!(call.args, ["-a", "Steam"]);

        let root = answering("0\n", true);
        assert_eq!(launch_app(&root, &spec, Platform::MacOS), Ok(None));
        let call = &root.calls_of(EffectKind::AppLaunch)[0];
        assert_eq!(call.program, "/bin/launchctl");
        assert_eq!(call.args[..2], ["asuser", "501"]);
        assert_eq!(call.args[call.args.len() - 2..], ["-a", "Steam"]);

        let missing = answering("501\n", false);
        let error = launch_app(&missing, &spec, Platform::MacOS).unwrap_err();
        assert!(error.contains("Unable to find application"), "{error}");
    }

    #[test]
    fn a_linux_program_is_spawned_directly() {
        let host = crate::FakeHost::new();
        let mut spec = chrome_spec();
        spec.program = "google-chrome".into();
        let pid = launch_app(&host, &spec, Platform::Linux).unwrap();
        assert_eq!(pid, Some(crate::FakeHost::FAKE_PID));
        assert_eq!(
            host.calls_of(EffectKind::AppLaunch)[0].program,
            "google-chrome"
        );
    }

    #[test]
    fn relative_paths_are_confined() {
        assert_eq!(
            validate_relative_path("a/./b").unwrap(),
            PathBuf::from("a/b")
        );
        assert!(validate_relative_path("../x").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path("a/../../x").is_err());
        assert!(validate_relative_path("").is_err());
    }

    #[test]
    fn conflicts_get_numbered_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        assert_eq!(conflict_free_path(&path), path);
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(conflict_free_path(&path), dir.path().join("report (1).pdf"));
        std::fs::write(dir.path().join("report (1).pdf"), b"x").unwrap();
        assert_eq!(conflict_free_path(&path), dir.path().join("report (2).pdf"));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_a_conflict_not_a_free_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &path).unwrap();
        assert_eq!(conflict_free_path(&path), dir.path().join("report (1).pdf"));
    }

    #[test]
    fn request_patterns_and_nested_gitignores() {
        let mut rules = IgnoreRules::from_patterns(&["*.log".into(), "build/".into()]).unwrap();
        rules
            .add_gitignore(Path::new("pkg"), b"secret.txt\n!keep.log\n")
            .unwrap();
        assert!(rules.is_ignored(Path::new("a.log"), false));
        assert!(rules.is_ignored(Path::new("build/out.o"), false));
        assert!(rules.is_ignored(Path::new("pkg/secret.txt"), false));
        assert!(
            !rules.is_ignored(Path::new("secret.txt"), false),
            "nested rule is scoped"
        );
        assert!(
            !rules.is_ignored(Path::new("pkg/keep.log"), false),
            "negation wins when deeper"
        );
        assert!(!rules.is_ignored(Path::new("src/main.rs"), false));
    }

    #[test]
    fn a_gitignore_is_read_as_git_reads_it() {
        let mut rules = IgnoreRules::default();
        let contents = b"\xef\xbb\xbf.env\n[abc\n[z-a]\ncaf\xe9\nsecret.txt\r\n";
        rules.add_gitignore(Path::new(""), contents).unwrap();
        for ignored in [".env", "secret.txt", "deep/secret.txt"] {
            assert!(rules.is_ignored(Path::new(ignored), false), "{ignored}");
        }
        for kept in ["a", "[abc", "caf\u{e9}", "main.rs"] {
            assert!(!rules.is_ignored(Path::new(kept), false), "{kept}");
        }
    }

    fn delivery<'a>(ledgers: &'a LedgerStore, import_id: &'a str) -> Delivery<'a> {
        Delivery {
            ledgers,
            import_id,
            expires_at_ms: 0,
        }
    }

    fn wipe(receiver: &Receiver, ledgers: &LedgerStore, id: &str) -> crate::WipeReport {
        ledgers
            .wipe_and_forget(id, &receiver.dest_home, &*receiver.host)
            .unwrap()
            .expect("ledgered")
    }

    fn chrome_bundle() -> Vec<u8> {
        crate::importers::fixtures::bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, b"[]"),
                (
                    ".config/google-chrome/Default/Cookies",
                    0o600,
                    b"COOKIE-BYTES",
                ),
                (
                    ".config/google-chrome/Default/Local Storage/x.log",
                    0o600,
                    b"LOCAL-STORAGE-BYTES",
                ),
            ],
        )
    }

    /// The importer reports exactly what it wrote, and a wipe of that record
    /// removes exactly that: pre-existing neighbours stay.
    #[test]
    fn import_reports_what_it_wrote_and_wipe_removes_exactly_that() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let parent = h
            .join(crate::layout::chrome::user_data_dir_for(Platform::current()))
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("unrelated"), b"keep").unwrap();
        let receiver = Receiver::with_host(h.to_path_buf(), Arc::new(crate::FakeHost::new()));
        let state = tempfile::tempdir().unwrap();
        let ledgers = LedgerStore::new(state.path());
        let outcome = receiver
            .import_bytes(&chrome_bundle(), "chrome", false, &delivery(&ledgers, "i"))
            .unwrap();
        let record = &outcome.record;
        // The two profile files, and the note that a signed-in browser is there.
        let note = h.join(crate::importers::chrome::SIGNED_IN_BROWSER_NOTE);
        assert_eq!(record.files.len(), 3, "{record:?}");
        assert!(record.wrote(&note));
        assert!(record
            .files
            .iter()
            .all(|f| f.path.is_file() && f.path.starts_with(h)));
        assert!(!record.created_dirs.contains(&parent));
        assert!(record
            .created_dirs
            .iter()
            .all(|d| (d.starts_with(&parent) || note.starts_with(d)) && d.is_dir()));
        let report = wipe(&receiver, &ledgers, "i");
        assert!(report.complete() && report.refused.is_empty(), "{report:?}");
        assert!(record.files.iter().all(|f| !f.path.exists()));
        assert!(record.created_dirs.iter().all(|d| !d.exists()));
        assert_eq!(std::fs::read(parent.join("unrelated")).unwrap(), b"keep");
    }

    /// A bundle that fails part way is undone: nothing it wrote remains.
    #[test]
    fn failed_import_leaves_nothing_behind() {
        let mut bytes = chrome_bundle();
        // Corrupt the last entry's content, so the first entry lands before
        // the checksum failure.
        let needle = b"LOCAL-STORAGE-BYTES";
        let pos = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        bytes[pos] ^= 0xff;
        let home = tempfile::tempdir().unwrap();
        let receiver =
            Receiver::with_host(home.path().to_path_buf(), Arc::new(crate::FakeHost::new()));
        let state = tempfile::tempdir().unwrap();
        let ledgers = LedgerStore::new(state.path());
        let error = receiver
            .import_bytes(&bytes, "chrome", false, &delivery(&ledgers, "i"))
            .unwrap_err();
        assert!(matches!(error, ImportError::Failed(_)), "{error}");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }
}
