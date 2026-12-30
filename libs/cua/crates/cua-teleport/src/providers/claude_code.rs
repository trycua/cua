// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Claude Code session export.
//!
//! Moves an authenticated Claude Code CLI session from the source machine into a
//! Linux Cua Space so the destination can relaunch `claude` already logged in.
//! Modeled on the Chrome provider: a `manifest` for consent UIs and granular
//! `export_selected` capture ([`layout::claude_code`]); the receiver lands the
//! files in the guest home and opens a terminal running `claude`.
//!
//! Captured items:
//! - **Logged-in session** (`claude/.credentials.json`, sensitive, default
//!   checked): the OAuth token blob. On macOS it lives in the login Keychain
//!   (`security find-generic-password -s "Claude Code-credentials" -w`); older
//!   installs and non-macOS hosts keep it at `$HOME/.claude/.credentials.json`.
//! - **Config** (`claude/.claude.json`, default checked): `$HOME/.claude.json`,
//!   which carries onboarding/first-run state so the guest doesn't re-prompt.
//! - **Conversations** (`claude/projects/`, sensitive, *not* default checked):
//!   the per-project `*.jsonl` transcripts under `$HOME/.claude/projects/`.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bundle::{BundleWriter, DEFAULT_MAX_TOTAL_BYTES};
use crate::host::{HostEffects, default_host};
use crate::layout::claude_code::{
    APP_IDS as CLAUDE_CODE_APP_IDS, CONFIG_FILE, CONFIG_REL, CRED_REL, CREDENTIALS_FILE,
    KEYCHAIN_SERVICE, PROJECTS_DIR, PROJECTS_PREFIX,
};
use crate::providers::util::{add_dir_recursive, dir_len, file_len};
use crate::{
    AppRef, ExportProvider, ManifestItem, Platform, Result, TeleportError, TransferManifest,
    TransferScope, WindowRef,
};

/// The Claude Code session provider.
pub struct ClaudeCodeProvider {
    /// Test/override hook: when set, this directory stands in for `$HOME`
    /// instead of the process environment.
    home_override: Option<PathBuf>,
    /// Whether the macOS Keychain lookup is attempted before the on-disk
    /// fallback. Disabled by [`Self::without_keychain`] so tests never touch the
    /// developer's real credentials.
    allow_keychain: bool,
    max_total_bytes: u64,
    /// Every Keychain, `$HOME` and authorization effect goes through this.
    host: Arc<dyn HostEffects>,
}

impl Default for ClaudeCodeProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCodeProvider {
    pub fn new() -> Self {
        Self {
            home_override: None,
            allow_keychain: true,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            host: default_host(),
        }
    }

    /// Act on `host` instead of [`default_host`].
    pub fn with_host(mut self, host: Arc<dyn HostEffects>) -> Self {
        self.host = host;
        self
    }

    /// Override the source home directory (used by tests and callers that know
    /// the exact home path).
    pub fn with_home(mut self, dir: impl Into<PathBuf>) -> Self {
        self.home_override = Some(dir.into());
        self
    }

    /// Disable the macOS Keychain lookup so capture reads only the on-disk
    /// fallback file (used by tests to stay hermetic — no `security` call).
    pub fn without_keychain(mut self) -> Self {
        self.allow_keychain = false;
        self
    }

    /// Set the total-size guard for exported bundles.
    pub fn with_max_total_bytes(mut self, bytes: u64) -> Self {
        self.max_total_bytes = bytes;
        self
    }

    /// Resolve the source home directory for the given platform.
    fn source_home(&self, _platform: Platform) -> Option<PathBuf> {
        if let Some(dir) = &self.home_override {
            return Some(dir.clone());
        }
        self.host.home_dir()
    }
}

/// Read the Claude Code OAuth credentials at runtime.
///
/// Prefers the macOS login Keychain (`security find-generic-password -s
/// "Claude Code-credentials" -w`), which is where the current CLI stores them,
/// and falls back to `$HOME/.claude/.credentials.json` when the Keychain lookup
/// fails (non-macOS hosts, older installs, or a denied prompt). The returned
/// bytes are the JSON blob `{"claudeAiOauth":{accessToken,refreshToken,...}}`.
pub fn read_claude_credentials(host: &dyn HostEffects) -> io::Result<Vec<u8>> {
    read_claude_credentials_inner(host, true, host.home_dir())
}

/// Inner form of [`read_claude_credentials`] with the Keychain lookup and home
/// directory injected, so tests can exercise the on-disk fallback path without
/// ever invoking `security` against real credentials.
fn read_claude_credentials_inner(
    host: &dyn HostEffects,
    allow_keychain: bool,
    home: Option<PathBuf>,
) -> io::Result<Vec<u8>> {
    if allow_keychain
        && let Some(bytes) = crate::keychain::read_secret(host, KEYCHAIN_SERVICE, None)
    {
        return Ok(bytes);
    }
    let home = home.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "could not resolve home directory")
    })?;
    std::fs::read(credentials_fallback_path(&home))
}

/// `$HOME/.claude/.credentials.json` — the on-disk credential fallback.
fn credentials_fallback_path(home: &Path) -> PathBuf {
    home.join(CREDENTIALS_FILE)
}

/// Count the immediate subdirectories of `$HOME/.claude/projects` — Claude Code
/// stores one directory per project, each holding that project's `*.jsonl`
/// transcripts. `None` when the directory is missing so the consent UI falls
/// back to the byte size.
fn count_project_dirs(projects_dir: &Path) -> Option<u64> {
    let entries = std::fs::read_dir(projects_dir).ok()?;
    let count = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .count();
    Some(count as u64)
}

/// Build a [`ManifestItem`], turning an optional `(count, noun)` into the split
/// `count`/`count_noun` fields.
fn manifest_item(
    label: &str,
    rel_path: &str,
    est_bytes: u64,
    sensitive: bool,
    default_checked: bool,
    count: Option<(u64, &str)>,
) -> ManifestItem {
    let (count, count_noun) = match count {
        Some((n, noun)) => (Some(n), Some(noun.to_string())),
        None => (None, None),
    };
    ManifestItem {
        label: label.to_string(),
        rel_path: rel_path.to_string(),
        est_bytes,
        count,
        count_noun,
        sensitive,
        default_checked,
    }
}

impl ExportProvider for ClaudeCodeProvider {
    fn id(&self) -> &str {
        "claude-code"
    }

    fn host(&self) -> &dyn HostEffects {
        &*self.host
    }

    fn display_name(&self) -> &str {
        "Claude Code"
    }

    fn platform_supported(&self, platform: Platform) -> bool {
        matches!(platform, Platform::MacOS | Platform::Linux)
    }

    fn install_probe(&self) -> Option<crate::InstallProbe> {
        Some(crate::InstallProbe::on_path("claude"))
    }

    fn matches(&self, app: &AppRef) -> bool {
        CLAUDE_CODE_APP_IDS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&app.app_id))
    }

    fn app_ids(&self) -> &[&str] {
        CLAUDE_CODE_APP_IDS
    }

    fn manifest(
        &self,
        app: &AppRef,
        _window: Option<&WindowRef>,
        scope: TransferScope,
    ) -> Result<TransferManifest> {
        let home = self
            .source_home(app.platform)
            .ok_or_else(|| TeleportError::Provider("could not resolve home directory".into()))?;

        let mut items = Vec::new();

        // Logged-in session (default checked, sensitive). Estimated from the
        // fallback file when present; the Keychain is not probed here so the
        // manifest never triggers a credential prompt.
        items.push(manifest_item(
            "Logged-in session",
            CRED_REL,
            file_len(&credentials_fallback_path(&home)),
            true,
            true,
            None,
        ));

        // Config (default checked, not sensitive).
        items.push(manifest_item(
            "Config",
            CONFIG_REL,
            file_len(&home.join(CONFIG_FILE)),
            false,
            true,
            None,
        ));

        // Conversations (sensitive, NOT default checked) — only offered for a
        // full-profile transfer, matching Chrome's scope gating.
        if scope == TransferScope::FullProfile {
            let projects_dir = home.join(PROJECTS_DIR);
            items.push(manifest_item(
                "Conversations",
                &format!("{PROJECTS_PREFIX}/"),
                dir_len(&projects_dir),
                true,
                false,
                count_project_dirs(&projects_dir).map(|n| (n, "projects")),
            ));
        }

        let notes = vec![
            "The logged-in session includes an OAuth token that grants access to your Claude account.".to_string(),
            "Conversations carry your project transcripts and are unchecked by default.".to_string(),
        ];

        let total_est_bytes = items.iter().map(|item| item.est_bytes).sum();
        Ok(TransferManifest {
            provider_id: self.id().to_string(),
            app_display_name: app.display_name.clone(),
            scope,
            items,
            total_est_bytes,
            notes,
        })
    }

    fn capture_selected(
        &self,
        app: &AppRef,
        scope: TransferScope,
        include: Option<&HashSet<String>>,
        out: &mut dyn Write,
    ) -> Result<()> {
        let home = self
            .source_home(app.platform)
            .ok_or_else(|| TeleportError::Provider("could not resolve home directory".into()))?;

        let mut writer = BundleWriter::with_limit(
            out,
            self.id(),
            app.display_name.clone(),
            scope,
            self.max_total_bytes,
        );

        // `None` means "everything the scope implies"; a set restricts capture
        // to the checked `rel_path`s (as reported by `manifest`).
        let wants = |rel: &str| include.is_none_or(|set| set.contains(rel));

        // Logged-in session: Keychain first, on-disk fallback second. Skipped
        // (rather than fatal) when neither yields anything, mirroring the
        // best-effort capture of the other items.
        if wants(CRED_REL)
            && let Ok(bytes) =
                read_claude_credentials_inner(&*self.host, self.allow_keychain, Some(home.clone()))
        {
            writer.add_bytes(CRED_REL, 0o600, &bytes)?;
        }

        // Config, with the host's machine-specific state stripped out. The
        // item is not a consented secret, so an API key in it travels only
        // with the logged-in session. A config that cannot be sanitized may
        // hold any of what sanitizing removes: it stays home.
        if wants(CONFIG_REL)
            && let Ok(raw) = std::fs::read(home.join(CONFIG_FILE))
        {
            match sanitize_claude_config(&raw, wants(CRED_REL)) {
                Some(clean) => writer.add_bytes(CONFIG_REL, 0o600, &clean)?,
                None => tracing::warn!("the Claude Code config is not valid JSON; not sent"),
            }
        }

        // Conversations (full profile only). The manifest advertises the
        // directory as `claude/projects/`, so that is the selection key.
        if scope == TransferScope::FullProfile && wants(&format!("{PROJECTS_PREFIX}/")) {
            let projects_dir = home.join(PROJECTS_DIR);
            if projects_dir.is_dir() {
                add_dir_recursive(&mut writer, &projects_dir, PROJECTS_PREFIX)?;
            }
        }

        writer.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::BundleReader;
    use crate::host::{EffectKind, FakeHost};
    use std::io::Cursor;

    /// Build a fake `$HOME` with credentials, config, and two project dirs.
    fn fake_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let claude = home.join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"fixture-access"}}"#,
        )
        .unwrap();
        std::fs::write(home.join(".claude.json"), br#"{"onboarding":true}"#).unwrap();
        let projects = claude.join("projects");
        for name in ["-Users-x-proj-a", "-Users-x-proj-b"] {
            let proj = projects.join(name);
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::write(proj.join("session.jsonl"), b"{\"type\":\"user\"}\n").unwrap();
        }
        dir
    }

    fn app() -> AppRef {
        AppRef {
            app_id: "claude-code".into(),
            display_name: "Claude Code".into(),
            platform: Platform::MacOS,
        }
    }

    fn provider_for(home: &Path) -> ClaudeCodeProvider {
        ClaudeCodeProvider::new().without_keychain().with_home(home)
    }

    #[test]
    fn manifest_shape_and_defaults() {
        let home = fake_home();
        let provider = provider_for(home.path());
        let manifest = provider
            .manifest(&app(), None, TransferScope::FullProfile)
            .unwrap();
        assert_eq!(manifest.provider_id, "claude-code");

        let session = manifest
            .items
            .iter()
            .find(|i| i.label == "Logged-in session")
            .unwrap();
        assert_eq!(session.rel_path, CRED_REL);
        assert!(session.sensitive);
        assert!(session.default_checked);

        let config = manifest.items.iter().find(|i| i.label == "Config").unwrap();
        assert_eq!(config.rel_path, CONFIG_REL);
        assert!(!config.sensitive);
        assert!(config.default_checked);

        let convos = manifest
            .items
            .iter()
            .find(|i| i.label == "Conversations")
            .unwrap();
        assert_eq!(convos.rel_path, format!("{PROJECTS_PREFIX}/"));
        assert!(convos.sensitive);
        assert!(!convos.default_checked, "conversations must be opt-in");
        assert_eq!(convos.count, Some(2));
        assert_eq!(convos.count_noun.as_deref(), Some("projects"));
    }

    #[test]
    fn manifest_tabs_scope_omits_conversations() {
        let home = fake_home();
        let provider = provider_for(home.path());
        let manifest = provider
            .manifest(&app(), None, TransferScope::TabsOnly)
            .unwrap();
        assert!(
            manifest
                .items
                .iter()
                .any(|i| i.label == "Logged-in session")
        );
        assert!(manifest.items.iter().any(|i| i.label == "Config"));
        assert!(!manifest.items.iter().any(|i| i.label == "Conversations"));
    }

    #[test]
    fn credentials_fallback_reads_the_on_disk_file() {
        // Hermetic: keychain disabled, HOME pointed at a fixture dir. This
        // exercises exactly the runtime fallback branch without invoking
        // `security` against real credentials.
        let home = fake_home();
        let bytes =
            read_claude_credentials_inner(&FakeHost::new(), false, Some(home.path().to_path_buf()))
                .unwrap();
        assert_eq!(
            bytes,
            br#"{"claudeAiOauth":{"accessToken":"fixture-access"}}"#
        );

        // Missing file surfaces an error (so export can skip it).
        let empty = tempfile::tempdir().unwrap();
        assert!(
            read_claude_credentials_inner(
                &FakeHost::new(),
                false,
                Some(empty.path().to_path_buf())
            )
            .is_err()
        );
    }

    #[test]
    fn full_export_packs_credentials_config_and_transcripts() {
        let home = fake_home();
        let provider = provider_for(home.path());

        let mut bundle = Vec::new();
        provider
            .export(&app(), TransferScope::FullProfile, &mut bundle)
            .unwrap();
        let reader = BundleReader::open(Cursor::new(bundle)).unwrap();
        assert_eq!(reader.header().provider_id, "claude-code");
        let entries = reader.read_all().unwrap();
        let cred = entries.iter().find(|e| e.rel_path == CRED_REL).unwrap();
        assert_eq!(
            cred.bytes,
            br#"{"claudeAiOauth":{"accessToken":"fixture-access"}}"#
        );
        assert_eq!(cred.mode & 0o777, 0o600);
        assert!(entries.iter().any(|e| e.rel_path == CONFIG_REL));
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.rel_path.starts_with(PROJECTS_PREFIX))
                .count(),
            2
        );
    }

    /// With the Keychain allowed, credentials come from `security` through the
    /// injected host (macOS), never from the real Keychain.
    #[test]
    fn keychain_credentials_go_through_the_injected_host() {
        use crate::host::HostOutput;
        let host = FakeHost::new().with_responder(|_| Ok(HostOutput::ok("{\"k\":1}\n")));
        let bytes = read_claude_credentials_inner(&host, true, None).unwrap();
        assert_eq!(bytes, br#"{"k":1}"#);
        let calls = host.calls_of(EffectKind::KeychainRead);
        assert_eq!(calls.len(), 1);
        // An unattended export does not wait for ever on the prompt.
        assert!(calls[0].timeout.is_some());
    }

    /// Credentials with an accent or a line break in them are printed as hex
    /// by `security`: the bundle carries the JSON, not that text.
    #[test]
    fn keychain_credentials_printed_as_hex_arrive_as_json() {
        use crate::host::HostOutput;
        let host = FakeHost::new().with_responder(|c| {
            Ok(if c.args.iter().any(|a| a == "-w") {
                HostOutput::ok("7b226f7267223a224a6f73c3a9227d\n")
            } else {
                HostOutput {
                    success: true,
                    stdout: Vec::new(),
                    stderr:
                        br#"password: 0x7B226F7267223A224A6F73C3A9227D  "{"org":"Jos\303\251"}""#
                            .to_vec(),
                }
            })
        });
        let bytes = read_claude_credentials_inner(&host, true, None).unwrap();
        assert_eq!(bytes, "{\"org\":\"Jos\u{e9}\"}".as_bytes());
    }

    #[test]
    fn export_selected_writes_only_the_checked_items() {
        let home = fake_home();
        let provider = provider_for(home.path());

        // Check only the config item.
        let include: HashSet<String> = [CONFIG_REL.to_string()].into_iter().collect();
        let mut bundle = Vec::new();
        provider
            .export_selected(
                &app(),
                TransferScope::FullProfile,
                Some(&include),
                &mut bundle,
            )
            .unwrap();

        let paths: Vec<_> = BundleReader::open(Cursor::new(bundle))
            .unwrap()
            .header()
            .entries
            .iter()
            .map(|e| e.rel_path.clone())
            .collect();
        assert_eq!(
            paths,
            vec![CONFIG_REL.to_string()],
            "only config: {paths:?}"
        );
    }

    #[test]
    fn export_selected_conversations_only_packs_project_files() {
        let home = fake_home();
        let provider = provider_for(home.path());

        let include: HashSet<String> = [format!("{PROJECTS_PREFIX}/")].into_iter().collect();
        let mut bundle = Vec::new();
        provider
            .export_selected(
                &app(),
                TransferScope::FullProfile,
                Some(&include),
                &mut bundle,
            )
            .unwrap();

        let paths: Vec<_> = BundleReader::open(Cursor::new(bundle))
            .unwrap()
            .header()
            .entries
            .iter()
            .map(|e| e.rel_path.clone())
            .collect();
        assert!(
            !paths.iter().any(|p| p == CRED_REL),
            "no credentials: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p == CONFIG_REL),
            "no config: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .all(|p| p.starts_with(&format!("{PROJECTS_PREFIX}/"))),
            "only project files: {paths:?}"
        );
        assert_eq!(paths.len(), 2, "two project transcripts: {paths:?}");
    }

    /// Captures the items `include` of the fixture home as (path, text).
    fn captured(home: &Path, include: &[&str]) -> Vec<(String, String)> {
        let include: HashSet<String> = include.iter().map(|s| s.to_string()).collect();
        let mut bundle = Vec::new();
        provider_for(home)
            .export_selected(
                &app(),
                TransferScope::FullProfile,
                Some(&include),
                &mut bundle,
            )
            .unwrap();
        BundleReader::open(Cursor::new(bundle))
            .unwrap()
            .read_all()
            .unwrap()
            .into_iter()
            .map(|e| (e.rel_path, String::from_utf8_lossy(&e.bytes).into_owned()))
            .collect()
    }

    /// Config is not a consented secret: a key in it needs the session item.
    #[test]
    fn the_config_alone_never_carries_a_credential() {
        let home = fake_home();
        let config = home.path().join(".claude.json");
        std::fs::write(
            &config,
            br#"{"theme":"dark","primaryApiKey":"fixture-key"}"#,
        )
        .unwrap();
        let alone = captured(home.path(), &[CONFIG_REL]);
        assert_eq!(alone.len(), 1);
        assert!(alone[0].1.contains("dark") && !alone[0].1.contains("fixture-key"));
        let both = captured(home.path(), &[CONFIG_REL, CRED_REL]);
        assert!(both.iter().any(|(_, text)| text.contains("fixture-key")));
        // Cut off mid-write: what sanitizing would remove is still in it.
        std::fs::write(
            &config,
            br#"{"mcpServers":{"x":{"env":{"T":"fixture-tok"}}},"#,
        )
        .unwrap();
        assert_eq!(captured(home.path(), &[CONFIG_REL]), []);
    }

    #[cfg(unix)]
    #[test]
    fn transcript_links_are_never_followed() {
        let home = fake_home();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("id_ed25519"), b"fixture-private").unwrap();
        let project = home.path().join(".claude/projects/-Users-x-proj-a");
        let link = |to: &Path, name: &str| {
            std::os::unix::fs::symlink(to, project.join(name)).unwrap();
        };
        link(outside.path(), "dir");
        link(&outside.path().join("id_ed25519"), "file.jsonl");
        let got = captured(home.path(), &[&format!("{PROJECTS_PREFIX}/")]);
        assert_eq!(got.len(), 2, "only the two transcripts: {got:?}");
        assert!(!got.iter().any(|(_, text)| text.contains("fixture-private")));
    }

    #[test]
    fn export_selected_none_matches_full_export() {
        let home = fake_home();
        let provider = provider_for(home.path());

        let mut a = Vec::new();
        provider
            .export(&app(), TransferScope::FullProfile, &mut a)
            .unwrap();
        let mut b = Vec::new();
        provider
            .export_selected(&app(), TransferScope::FullProfile, None, &mut b)
            .unwrap();

        let paths = |bytes: Vec<u8>| -> Vec<String> {
            BundleReader::open(Cursor::new(bytes))
                .unwrap()
                .header()
                .entries
                .iter()
                .map(|e| e.rel_path.clone())
                .collect()
        };
        assert_eq!(paths(a), paths(b));
    }
}

/// Strip host-specific state from `~/.claude.json` before it travels.
///
/// These things in that file are meaningless -- and actively harmful -- on
/// another machine:
///
/// * `projects` is keyed by ABSOLUTE host paths (`/Users/<someone>/repo`). They
///   name directories the destination does not have, and they carry the shape of
///   the operator's filesystem into every Space.
/// * `mcpServers` point at binaries and scripts by host path. A destination
///   agent inherits servers it cannot start, and -- worse -- believes it already
///   has Unity/Spaces tooling, so it does not look for the Space's own. Their
///   `env` and `headers` also hold the tokens of other services.
/// * `env` is set for every session and is where people put API keys and cloud
///   tokens. The consent item says "Config", not "secrets".
/// * `githubRepoPaths` (and its `otherHostRepoPaths` twin) lists the operator's
///   checkouts, private repositories by name included.
///
/// Any other entry that is an absolute path, at any depth, names a file only the
/// source computer has, and goes too.
///
/// `primaryApiKey` is a credential, and `customApiKeyResponses` quotes the end of
/// each key the operator was asked about: they are kept only `with_credentials`,
/// when the logged-in session was selected (and so consented to and authorized)
/// too.
///
/// Everything else (account, preferences, onboarding state) is what the teleport
/// is actually for and is preserved. Returns None if the file is not JSON we
/// understand; such a file must not travel.
fn sanitize_claude_config(bytes: &[u8], with_credentials: bool) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let obj = v.as_object_mut()?;
    for key in ["mcpServers", "env", "githubRepoPaths", "otherHostRepoPaths"] {
        obj.remove(key);
    }
    if !with_credentials {
        obj.remove("primaryApiKey");
        obj.remove("customApiKeyResponses");
    }
    if let Some(projects) = obj.get_mut("projects").and_then(|p| p.as_object_mut()) {
        for project in projects.values_mut().filter_map(|p| p.as_object_mut()) {
            project.remove("mcpServers");
            project.remove("env");
        }
    }
    drop_host_paths(&mut v);
    serde_json::to_vec(&v).ok()
}

/// Removes every entry of `v`, at any depth, that is an absolute path or is
/// filed under one.
fn drop_host_paths(v: &mut serde_json::Value) {
    let is_path = |v: &serde_json::Value| v.as_str().is_some_and(is_absolute_path);
    match v {
        serde_json::Value::Object(map) => {
            map.retain(|key, value| !is_absolute_path(key) && !is_path(value));
            map.values_mut().for_each(drop_host_paths);
        }
        serde_json::Value::Array(items) => {
            items.retain(|item| !is_path(item));
            items.iter_mut().for_each(drop_host_paths);
        }
        _ => {}
    }
}

/// Whether `path` is absolute on the computer it came from, which need not be
/// this one's system: `/x`, `C:/x`, `C:\x` or `\\server\x`.
fn is_absolute_path(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with(['/', '\\']) || (b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

#[cfg(test)]
mod claude_config_sanitize_tests {
    use super::*;

    #[test]
    fn drops_windows_host_paths_too() {
        let raw = br#"{"projects": {
            "C:/work/repo": {"history": [1]},
            "d:\\work": {"history": [1]},
            "\\\\server\\share": {"history": [1]},
            "relative-key": {"keep": true}
        }}"#;
        let out = sanitize_claude_config(raw, true).expect("valid json");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let keys: Vec<_> = v["projects"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["relative-key"]);
    }

    #[test]
    fn drops_host_paths_and_mcp_servers_but_keeps_the_rest() {
        let raw = br#"{
            "oauthAccount": {"emailAddress": "a@b.c"},
            "theme": "dark",
            "mcpServers": {"unity-mcp": {"command": "/Users/someone/bin/x"}},
            "githubRepoPaths": {"acme/secret-repo": ["/Users/someone/repo"]},
            "terminalBackupPath": "/Users/someone/Library/x.plist",
            "nested": {"list": ["/Users/someone/a", "kept"], "at": "C:\\work"},
            "projects": {
                "/Users/someone/repo": {"history": [1]},
                "relative-key": {"keep": true}
            }
        }"#;
        let out = sanitize_claude_config(raw, true).expect("valid json");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();

        // The credential and preferences -- the point of the teleport -- survive.
        assert_eq!(v["oauthAccount"]["emailAddress"], "a@b.c");
        assert_eq!(v["theme"], "dark");

        // Host-specific state does not.
        assert!(v.get("mcpServers").is_none(), "mcpServers must not travel");
        let projects = v["projects"].as_object().unwrap();
        assert!(
            !projects.contains_key("/Users/someone/repo"),
            "absolute host paths must be dropped"
        );
        assert!(
            projects.contains_key("relative-key"),
            "non-path keys are kept"
        );
        // Neither do the checkouts it lists, nor a path anywhere else in it.
        let text = String::from_utf8(out).unwrap();
        for gone in ["/Users/", "C:", "secret-repo"] {
            assert!(!text.contains(gone), "{gone} travels in {text}");
        }
        assert_eq!(v["nested"]["list"], serde_json::json!(["kept"]));
    }

    #[test]
    fn secrets_go_unless_the_session_was_selected_too() {
        let raw = br#"{"theme": "dark", "primaryApiKey": "fixture-key",
            "customApiKeyResponses": {"approved": ["fixture-tail"]},
            "env": {"CLOUD_TOKEN": "fixture-tok"},
            "projects": {"rel": {"keep": 1, "env": {"T": "fixture-tok"},
                "mcpServers": {"x": {"env": {"T": "fixture-tok"}}}}}}"#;
        let text = |with| String::from_utf8(sanitize_claude_config(raw, with).unwrap()).unwrap();
        assert!(!text(false).contains("fixture-key"));
        assert!(!text(false).contains("fixture-tail"));
        assert!(text(true).contains("fixture-key") && text(true).contains("fixture-tail"));
        assert!(!text(true).contains("fixture-tok"));
        assert!(text(false).contains("dark") && text(false).contains("keep"));
        assert!(sanitize_claude_config(b"not json", true).is_none());
    }
}
