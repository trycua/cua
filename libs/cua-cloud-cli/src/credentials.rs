// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Credential storage using the OS keychain with an atomic `0600` file fallback.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{ensure_cua_dir, write_file_atomic};
use crate::error::{CliError, Result};

pub const KEYCHAIN_SERVICE_PROD: &str = "ai.cua.cloud.session";
pub const KEYCHAIN_SERVICE_STAGING: &str = "ai.cua.cloud.session.staging";
const KEYCHAIN_ACCOUNT: &str = "default";
const CREDENTIALS_FILE: &str = "cloud-credentials.json";

/// Persisted OIDC login session (or cached M2M token).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredSession {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix timestamp (seconds) when `access_token` expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Present only for cached `client_credentials` exchanges (never stores the secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

impl std::fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSession")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("org", &self.org)
            .field("issuer", &self.issuer)
            .field("subject", &self.subject)
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl StoredSession {
    /// Return true when the access token is expired or within `skew_secs` of expiry.
    pub fn is_expired(&self, skew_secs: u64) -> bool {
        let Some(exp) = self.expires_at else {
            return false;
        };
        now_unix_secs().saturating_add(skew_secs) >= exp
    }
}

/// On-disk fallback file schema (`~/.cua/cloud-credentials.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CredentialsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    production: Option<StoredSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging: Option<StoredSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m2m_production: Option<StoredSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m2m_staging: Option<StoredSession>,
}

/// Storage backend policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreBackend {
    /// Try OS keychain first, falling back to the `0600` file on failure.
    KeychainThenFile,
    /// Use only the `0600` file (headless environments, tests, `CUA_CREDENTIAL_STORE=file`).
    FileOnly,
}

/// Where a session was loaded from or saved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageLocation {
    Keychain,
    File,
}

/// Separate Cua Cloud credential store (`ai.cua.cloud.session[.staging]`).
#[derive(Debug, Clone)]
pub struct CredentialStore {
    cua_dir: PathBuf,
    staging: bool,
    backend: StoreBackend,
}

impl CredentialStore {
    /// Build a store using the standard keychain-with-file-fallback policy unless
    /// `CUA_CREDENTIAL_STORE=file` is set (or no D-Bus session exists on Linux).
    pub fn new(cua_dir: PathBuf, staging: bool) -> Self {
        let force_file = std::env::var("CUA_CREDENTIAL_STORE")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("file"));
        #[cfg(target_os = "linux")]
        let no_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
            .filter(|v| !v.is_empty())
            .is_none();
        #[cfg(not(target_os = "linux"))]
        let no_dbus = false;

        let backend = if force_file || no_dbus {
            StoreBackend::FileOnly
        } else {
            StoreBackend::KeychainThenFile
        };
        Self {
            cua_dir,
            staging,
            backend,
        }
    }

    /// Build a file-only store rooted at `cua_dir` (never contacts the OS keychain).
    pub fn file_only(cua_dir: PathBuf, staging: bool) -> Self {
        Self {
            cua_dir,
            staging,
            backend: StoreBackend::FileOnly,
        }
    }

    /// Return the OS keychain service identifier for this environment.
    pub fn service_name(&self) -> &'static str {
        if self.staging {
            KEYCHAIN_SERVICE_STAGING
        } else {
            KEYCHAIN_SERVICE_PROD
        }
    }

    /// Return the fallback credentials file path.
    pub fn file_path(&self) -> PathBuf {
        self.cua_dir.join(CREDENTIALS_FILE)
    }

    /// Return the root `~/.cua` directory path.
    pub fn cua_dir(&self) -> &Path {
        &self.cua_dir
    }

    /// Return true if this store targets staging.
    pub fn is_staging(&self) -> bool {
        self.staging
    }

    /// Load the stored interactive session, if present.
    pub fn load(&self) -> Result<Option<(StoredSession, StorageLocation)>> {
        if self.backend == StoreBackend::KeychainThenFile
            && let Some(session) = keychain_get(self.service_name())
        {
            return Ok(Some((session, StorageLocation::Keychain)));
        }
        let file = self.read_file()?;
        let slot = if self.staging {
            file.staging
        } else {
            file.production
        };
        Ok(slot.map(|s| (s, StorageLocation::File)))
    }

    /// Save the interactive session to the keychain, falling back to the `0600` file.
    pub fn save(&self, session: &StoredSession) -> Result<StorageLocation> {
        if self.backend == StoreBackend::KeychainThenFile
            && keychain_set(self.service_name(), session).is_ok()
        {
            let _ = self.clear_file_slot(false);
            return Ok(StorageLocation::Keychain);
        }
        let mut file = self.read_file()?;
        if self.staging {
            file.staging = Some(session.clone());
        } else {
            file.production = Some(session.clone());
        }
        self.write_file(&file)?;
        Ok(StorageLocation::File)
    }

    /// Delete any stored interactive session from both keychain and fallback file.
    pub fn delete(&self) -> Result<()> {
        if self.backend == StoreBackend::KeychainThenFile {
            keychain_delete(self.service_name());
        }
        self.clear_file_slot(false)
    }

    /// Load a cached M2M `client_credentials` token matching `client_id` and `issuer`.
    pub fn load_m2m(&self, client_id: &str, issuer: &str) -> Option<StoredSession> {
        let file = self.read_file().ok()?;
        let slot = if self.staging {
            file.m2m_staging
        } else {
            file.m2m_production
        }?;
        if slot.client_id.as_deref() == Some(client_id)
            && slot.issuer.as_deref() == Some(issuer)
            && !slot.is_expired(30)
        {
            Some(slot)
        } else {
            None
        }
    }

    /// Cache an M2M `client_credentials` access token (best-effort; never stores the secret).
    pub fn save_m2m(&self, session: &StoredSession) {
        let Ok(mut file) = self.read_file() else {
            return;
        };
        if self.staging {
            file.m2m_staging = Some(session.clone());
        } else {
            file.m2m_production = Some(session.clone());
        }
        let _ = self.write_file(&file);
    }

    fn clear_file_slot(&self, m2m: bool) -> Result<()> {
        let path = self.file_path();
        if !path.exists() {
            return Ok(());
        }
        let mut file = self.read_file()?;
        match (self.staging, m2m) {
            (false, false) => file.production = None,
            (true, false) => file.staging = None,
            (false, true) => file.m2m_production = None,
            (true, true) => file.m2m_staging = None,
        }
        if file.production.is_none()
            && file.staging.is_none()
            && file.m2m_production.is_none()
            && file.m2m_staging.is_none()
        {
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        self.write_file(&file)
    }

    fn read_file(&self) -> Result<CredentialsFile> {
        let path = self.file_path();
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CredentialsFile::default());
            }
            Err(e) => {
                return Err(CliError::General(format!(
                    "failed to read {}: {e}",
                    path.display()
                )));
            }
        };
        serde_json::from_str(&raw)
            .map_err(|e| CliError::General(format!("failed to parse {}: {e}", path.display())))
    }

    fn write_file(&self, data: &CredentialsFile) -> Result<()> {
        ensure_cua_dir(&self.cua_dir)?;
        let bytes = serde_json::to_vec_pretty(data)
            .map_err(|e| CliError::General(format!("failed to encode credentials: {e}")))?;
        write_file_atomic(&self.file_path(), &bytes, 0o600)
    }
}

/// Current Unix epoch time in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn keychain_get(service: &str) -> Option<StoredSession> {
    let entry = keyring::Entry::new(service, KEYCHAIN_ACCOUNT).ok()?;
    let raw = entry.get_password().ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn keychain_set(service: &str, session: &StoredSession) -> std::result::Result<(), ()> {
    let entry = keyring::Entry::new(service, KEYCHAIN_ACCOUNT).map_err(|_| ())?;
    let raw = serde_json::to_string(session).map_err(|_| ())?;
    entry.set_password(&raw).map_err(|_| ())
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn keychain_delete(service: &str) {
    if let Ok(entry) = keyring::Entry::new(service, KEYCHAIN_ACCOUNT) {
        let _ = entry.delete_credential();
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn keychain_get(_service: &str) -> Option<StoredSession> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn keychain_set(_service: &str, _session: &StoredSession) -> std::result::Result<(), ()> {
    Err(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn keychain_delete(_service: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names_are_separate_from_spaces() {
        let tmp = tempfile::tempdir().unwrap();
        let prod = CredentialStore::file_only(tmp.path().join(".cua"), false);
        let stg = CredentialStore::file_only(tmp.path().join(".cua"), true);
        assert_eq!(prod.service_name(), "ai.cua.cloud.session");
        assert_eq!(stg.service_name(), "ai.cua.cloud.session.staging");
        assert_ne!(prod.service_name(), "ai.cua.session");
    }

    #[test]
    fn file_fallback_creates_0700_dir_and_0600_file_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let cua_dir = tmp.path().join(".cua");
        let store = CredentialStore::file_only(cua_dir.clone(), false);
        let stg_store = CredentialStore::file_only(cua_dir.clone(), true);

        let prod_session = StoredSession {
            access_token: "prod-token".into(),
            refresh_token: Some("prod-refresh".into()),
            expires_at: Some(now_unix_secs() + 300),
            org: Some("acme".into()),
            issuer: Some("https://auth.cua.ai/realms/cyclops-cs".into()),
            subject: Some("user-1".into()),
            client_id: None,
        };
        let loc = store.save(&prod_session).unwrap();
        assert_eq!(loc, StorageLocation::File);

        let stg_session = StoredSession {
            access_token: "stg-token".into(),
            ..prod_session.clone()
        };
        stg_store.save(&stg_session).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&cua_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(store.file_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        // Verify no leftover temp files remain.
        let entries: Vec<_> = fs::read_dir(&cua_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![CREDENTIALS_FILE]);

        let (loaded, loc) = store.load().unwrap().unwrap();
        assert_eq!(loc, StorageLocation::File);
        assert_eq!(loaded, prod_session);
        assert_eq!(
            stg_store.load().unwrap().unwrap().0.access_token,
            "stg-token"
        );

        store.delete().unwrap();
        assert!(store.load().unwrap().is_none());
        assert!(stg_store.load().unwrap().is_some());

        stg_store.delete().unwrap();
        assert!(!store.file_path().exists());
    }

    #[test]
    fn expiry_check_respects_skew() {
        let now = now_unix_secs();
        let fresh = StoredSession {
            access_token: "t".into(),
            refresh_token: None,
            expires_at: Some(now + 120),
            org: None,
            issuer: None,
            subject: None,
            client_id: None,
        };
        assert!(!fresh.is_expired(30));

        let expiring = StoredSession {
            expires_at: Some(now + 10),
            ..fresh
        };
        assert!(expiring.is_expired(30));
    }

    #[test]
    fn stored_session_debug_redacts_tokens() {
        let session = StoredSession {
            access_token: "super-secret-access-token".into(),
            refresh_token: Some("super-secret-refresh-token".into()),
            expires_at: Some(12345),
            org: Some("acme".into()),
            issuer: Some("https://auth.example.com".into()),
            subject: Some("user-1".into()),
            client_id: Some("cid-1".into()),
        };
        let rendered = format!("{session:?}");
        assert!(!rendered.contains("super-secret-access-token"));
        assert!(!rendered.contains("super-secret-refresh-token"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("acme"));
    }
}
