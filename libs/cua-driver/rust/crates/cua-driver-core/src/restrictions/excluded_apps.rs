// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Application exclusions are a ceiling on every permission mode. A caller
//! may further narrow a capture, but cannot replace any host or session rule.

use super::{Decision, Evidence, Policy, Restrictions, Rule, UserFloor};
use crate::{
    os::{Os, Refusal, RefusalCode},
    CaptureFilter,
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Trusted configuration, accepted in the existing restrictions document.
/// Omission of the entire section keeps the ordinary unrestricted view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExcludedAppsPolicy {
    pub password_managers: bool,
    #[serde(alias = "excluded_bundle_ids", alias = "excludedBundleIds")]
    pub exclude_bundle_ids: Vec<String>,
    pub exclude_pids: Vec<u32>,
}

impl ExcludedAppsPolicy {
    pub fn sensitive() -> Self {
        Self {
            password_managers: true,
            ..Self::default()
        }
    }

    pub fn capture_filter(&self) -> Result<CaptureFilter, String> {
        let mut filter = CaptureFilter {
            exclude_bundle_ids: self.exclude_bundle_ids.clone(),
            exclude_pids: self.exclude_pids.clone(),
            ..CaptureFilter::default()
        };
        if self.password_managers {
            filter
                .exclude_bundle_ids
                .extend(SENSITIVE.iter().map(|id| id.to_string()));
        }
        if filter.is_empty() {
            return Err("excluded_apps must enable password_managers or specify exclusions".into());
        }
        filter.validate().map_err(|e| e.to_string())?;
        Ok(filter)
    }
}

/// A compiled rule is created only by the restrictions parser or a trusted
/// host. Keep the file alongside it so a damaged, removed or replaced policy
/// cannot silently weaken a running session.
#[derive(Clone)]
pub struct ExclusionRule {
    filter: CaptureFilter,
    source: Option<(PathBuf, Arc<str>)>,
}

impl std::fmt::Debug for ExclusionRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExclusionRule")
            .field("file_backed", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

impl ExclusionRule {
    pub(super) fn matches(&self, facts: &Evidence<'_>) -> bool {
        // Inventory and redacted context have no single recipient. Native
        // admission verifies each resolved recipient, including aliases.
        facts
            .pid
            .is_some_and(|p| self.filter.exclude_pids.contains(&p))
            || facts
                .names
                .iter()
                .map(String::as_str)
                .chain(facts.bundle)
                .any(|name| self.filter.excludes_id(name))
    }
}

impl Restrictions {
    pub fn with_excluded_apps(self, policy: ExcludedAppsPolicy) -> Result<Self, String> {
        let mut rule = Rule::new("*", Decision::Deny);
        rule.when.excluded = Some(Arc::new(ExclusionRule {
            filter: policy.capture_filter()?,
            source: None,
        }));
        Ok(self.intersect(
            &Policy {
                rules: vec![rule, Rule::new("*", Decision::Allow)],
                ..Default::default()
            }
            .into(),
        ))
    }

    pub fn from_policy_file(path: &Path) -> Result<Self, String> {
        let source = read_document(path, None).map_err(|error| read_error(path, error))?;
        Self::from_document(path, source.into())
    }

    pub(super) fn from_document(path: &Path, source: Arc<str>) -> Result<Self, String> {
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yaml" | "yml" | "json")
        ) {
            return Err(format!(
                "expected a YAML or JSON policy file: {}",
                path.display()
            ));
        }
        // YAML accepts some damaged JSON (e.g. trailing commas).
        if path.extension().is_some_and(|ext| ext == "json") {
            serde_json::from_str::<serde_json::Value>(&source)
                .map_err(|e| format!("invalid JSON policy {}: {e}", path.display()))?;
        }
        let mut policy =
            Self::parse(&source).map_err(|e| format!("invalid policy {}: {e}", path.display()))?;
        if let Some(exclusions) = Arc::make_mut(&mut policy.0)
            .iter_mut()
            .flat_map(|p| &mut Arc::make_mut(p).rules)
            .find_map(|r| r.when.excluded.as_mut())
        {
            let path =
                std::path::absolute(path).map_err(|e| format!("resolve policy path: {e}"))?;
            Arc::make_mut(exclusions).source = Some((path, source));
        }
        Ok(policy)
    }

    pub(crate) fn exclusions(&self) -> Option<Arc<Exclusions>> {
        let mut out = Exclusions::default();
        for rule in self.rules().filter_map(|r| r.when.excluded.as_ref()) {
            out.filter.add_exclusions(&rule.filter);
            if let Some(source) = &rule.source {
                out.files.push(source.clone());
            }
        }
        (!out.filter.is_empty()).then(|| Arc::new(out))
    }
}

#[derive(Default)]
pub(crate) struct Exclusions {
    pub filter: CaptureFilter,
    files: Vec<(PathBuf, Arc<str>)>,
}

pub(super) fn read_error(path: &Path, e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => format!(
            "configured permission policy path does not exist: {}",
            path.display()
        ),
        _ => format!("read policy {}: {e}", path.display()),
    }
}

pub(super) fn read_document(path: &Path, expected: Option<usize>) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    // A removed file replaced by a pipe or a device must not block input.
    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected a regular policy file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let limit = expected.map_or(u64::MAX, |n| (n as u64).saturating_add(1));
    let mut source = String::new();
    file.take(limit).read_to_string(&mut source)?;
    Ok(source)
}

impl Exclusions {
    /// The local IPC client can require an existing daemon to guard the
    /// same files and revisions without sending policy text or app names.
    pub(super) fn document_ids(&self) -> Vec<String> {
        use sha2::{Digest, Sha256};
        self.files
            .iter()
            .map(|(path, contents)| {
                let digest = Sha256::new()
                    .chain_update(path.as_os_str().as_encoded_bytes())
                    .chain_update([0])
                    .chain_update(contents.as_bytes())
                    .finalize();
                format!("{digest:x}")
            })
            .collect()
    }

    /// The live floor has already read these exact bytes on a blocking
    /// worker. Other documents (managed or supplied by an embedded host)
    /// retain their original check. Capture publication independently
    /// verifies every file, including the live one.
    pub(crate) async fn verify_admission(
        self: &Arc<Self>,
        floor: &UserFloor,
    ) -> Result<(), Refusal> {
        if self.files.iter().all(|(_, bytes)| floor.is_current(bytes)) {
            return Ok(());
        }
        let rules = self.clone();
        tokio::task::spawn_blocking(move || rules.verify())
            .await
            .unwrap_or_else(|_| Err(unavailable()))
    }

    pub fn verify(&self) -> Result<(), Refusal> {
        for (path, original) in &self.files {
            if !read_document(path, Some(original.len()))
                .is_ok_and(|text| text == original.as_ref())
            {
                return Err(unavailable());
            }
        }
        Ok(())
    }
}

fn unavailable() -> Refusal {
    Refusal::new(RefusalCode::PermissionDenied,
        "The exclusion policy changed or cannot be read. Restore the policy or restart the driver with a valid policy.")
        .reason("exclusion_policy_unavailable")
}

impl CaptureFilter {
    pub(crate) fn add_exclusions(&mut self, other: &Self) {
        self.exclude_bundle_ids
            .extend_from_slice(&other.exclude_bundle_ids);
        self.exclude_pids.extend_from_slice(&other.exclude_pids);
    }

    pub(crate) fn excludes_target<B: Os>(&self, os: &B, pid: u32, window: Option<u64>) -> bool {
        if self.exclude_pids.contains(&pid) || window.is_some_and(|id| !self.allows_window(id)) {
            return true;
        }
        if let Some(hosted) = window.and_then(|w| os.hosted_app(pid, w)) {
            let aliases = os.app_identifiers(hosted, None);
            if self.excludes(Some(hosted), aliases.iter().map(String::as_str)) {
                return true;
            }
        }
        if self.exclude_bundle_ids.is_empty() {
            return false;
        }
        let names = os.app_identifiers(pid, window);
        self.excludes(Some(pid), names.iter().map(String::as_str))
    }
}

pub(crate) fn excluded_target() -> Refusal {
    Refusal::new(
        RefusalCode::PermissionDenied,
        "An excluded application or an unverified target cannot be read or controlled.",
    )
    .reason("app_excluded")
}

// Process stems also match .exe. Dotted descendants cover helpers, browser
// bridges, and launchers without matching an unrelated sibling prefix.
const SENSITIVE: &[&str] = &[
    "1password",
    "onepassword",
    "com.1password",
    "com.onepassword.onepassword",
    "com.agilebits",
    "2bua8c4s2c.com.agilebits",
    "2bua8c4s2c.com.1password",
    "keychain access",
    "keychainaccess",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "passwords",
    "bitwarden",
    "com.bitwarden.desktop",
    "com.bitwarden.mac",
    "dashlane",
    "com.dashlane.dashlanephonefinal",
    "com.dashlane.dashlane",
    "nordpass",
    "com.nordsec.nordpass",
    "com.nordpass.macos.nordpass",
    "com.nordpass.nordpass",
    "proton pass",
    "proton-pass",
    "protonpass",
    "me.proton.pass",
    "ch.protonmail.pass",
    "lastpass",
    "com.lastpass.lastpass",
    "com.lastpass.lastpassmacdesktop",
    "keepassxc",
    "org.keepassxc.keepassxc",
    "org.keepassx.keepassxc",
    "keepassx",
    "org.keepassx.keepassx",
    "onekeepass",
    "com.onekeepass.onekeepass",
    "keepass",
    "keepass2",
    "macpass",
    "com.hicknhacksoftware.macpass",
    "keeweb",
    "net.antelle.keeweb",
    "strongbox",
    "com.markmcguill.strongbox",
    "enpass",
    "in.sinew.enpass",
    "in.sinew.enpass-desktop",
    "keeper",
    "keeperpasswordmanager",
    "com.keepersecurity.passwordmanager",
    "com.callpod.keepermac",
    "roboform",
    "com.sibersystems.roboform",
    "com.sibersystems.roboformmac",
    "stickypassword",
    "stpass",
    "buttercup",
    "buttercup-desktop",
    "pw.buttercup.desktop",
    "elpass",
    "app.elpass.macos",
    "authpass",
    "app.authpass.authpass",
    "pwsafe",
    "org.pwsafe.pwsafe",
    "seahorse",
    "org.gnome.seahorse",
    "secrets",
    "com.outercorner.secrets",
    "com.outercorner.secrets4",
    "org.gnome.world.secrets",
    "org.gnome.passwordsafe",
    "app.drey.keyrack",
    "keyrack",
    "kwalletmanager5",
    "org.kde.kwalletmanager5",
    "kwalletmanager",
    "org.kde.kwalletmanager",
    "kwalletd5",
    "kwalletd6",
    "ksecretd",
    "keepsecret",
    "org.kde.keepsecret",
    "com.trycua.live",
    "cua-live",
    "cua live",
    "securityagent",
    "com.apple.securityagent",
    "com.apple.coreservicesuiagent",
    "com.apple.usernotificationcenter",
    "com.apple.localauthentication.uihost",
    "com.apple.localauthentication.uiagent",
    "com.apple.coreauthui",
    "com.apple.security.authorizationhost",
    "consent.exe",
    "credentialuibroker.exe",
    "lockapp.exe",
    "logonui.exe",
    "securityhealthhost.exe",
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
    "gcr-prompter",
    "pinentry",
    "pinentry-gnome3",
    "pinentry-qt",
    "pinentry-gtk-2",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_helpers_process_stems_and_user_rules_are_additive() {
        let base = Restrictions::parse("excluded_apps: {password_managers: true}").unwrap();
        let user = Restrictions::parse("allow: {tools: [click]}\nexcluded_apps: {exclude_pids: [9], exclude_bundle_ids: [org.custom]}").unwrap();
        let policy = base.intersect(&user).exclusions().unwrap();
        for name in [
            "com.agilebits.OnePassword7.helper",
            "com.1password.browser-helper",
            "KeePassXC.exe",
            "org.keepassx.KeePassXC",
            "Bitwarden",
            "Passwords",
            "COM.APPLE.KEYCHAINACCESS",
            "Proton-Pass",
            "com.outercorner.Secrets",
            "in.sinew.enpass-desktop",
            "org.custom.worker",
            r"C:\Apps\LastPass.exe",
        ] {
            assert!(policy.filter.excludes_id(name), "{name}");
        }
        assert!(policy.filter.excludes(Some(9), ["other"]));
        assert!(!policy.filter.excludes(Some(90), ["org.customized"]));
        assert!(Restrictions::default().exclusions().is_none());
    }

    #[test]
    fn invalid_or_empty_exclusion_sections_are_not_an_opt_out() {
        for section in [
            "null",
            "{}",
            "{password_managers: false}",
            "{exclude_pids: [0]}",
            "{exclude_pids: [-1]}",
            "{exclude_bundle_ids: [' ']}",
            "{exclude_bundle_ids: ['foo.*']}",
            "{password_manager: true}",
            "{exclude_bundle_ids: 1}",
            "{exclude_pids: [1], exclude_pids: [2]}",
        ] {
            assert!(
                Restrictions::parse(&format!("excluded_apps: {section}")).is_err(),
                "{section}"
            );
        }
    }
}
