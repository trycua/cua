//! Provider API keys and the Cua identity each one maps to.
//!
//! `keys.json` (0600) under the provider's directory:
//!
//! ```json
//! {"keys": [{"key": "e2b_…", "label": "default"},
//!           {"key": "e2b_…", "label": "ci", "daemon": "http://127.0.0.1:7777", "token": "…"}]}
//! ```
//!
//! A key without `daemon`/`token` uses the ambient Cua identity (the
//! running daemon, else an embedded runtime). A key with them uses that
//! daemon and token: one gateway can front several Cua identities. Each
//! key only sees the sandboxes it created.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyEntry {
    pub key: String,
    #[serde(default)]
    pub label: String,
    /// Cua daemon address for this key (socket path or loopback URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon: Option<String>,
    /// Cua daemon token for this key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl std::fmt::Debug for KeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyEntry")
            .field("key", &"<redacted>")
            .field("label", &self.label)
            .field("daemon", &self.daemon)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl KeyEntry {
    /// A short, non-secret id for records and logs.
    pub fn id(&self) -> String {
        use sha2::Digest;
        hex::encode(&sha2::Sha256::digest(self.key.as_bytes())[..6])
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Keys {
    pub keys: Vec<KeyEntry>,
}

impl Keys {
    /// Loads `path`, creating it with one new key (`<prefix><40 hex>`) when
    /// it does not exist.
    pub fn load_or_create(path: &Path, prefix: &str) -> std::io::Result<Keys> {
        let found: Option<Keys> = crate::tls::read_optional_json(path)?;
        let make_default = || Keys {
            keys: vec![KeyEntry {
                key: new_key(prefix),
                label: "default".into(),
                daemon: None,
                token: None,
            }],
        };
        if let Some(found) = found {
            if !found.keys.is_empty() {
                return Ok(found);
            }
            // A key file without a key: this one is its first.
            let keys = make_default();
            keys.save(path)?;
            return Ok(keys);
        }
        let keys = make_default();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        match crate::tls::write_new_file(path, &keys.json(), 0o600) {
            Ok(()) => Ok(keys),
            // Another process made the file meanwhile: its key is the key.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => crate::tls::read_json(path),
            Err(e) => Err(e),
        }
    }

    fn json(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).expect("keys")
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::tls::write_file(path, &self.json(), 0o600)
    }

    /// The entry for a presented key (constant-time comparison).
    pub fn find(&self, presented: &str) -> Option<&KeyEntry> {
        let mut found = None;
        for k in &self.keys {
            if bool::from(k.key.as_bytes().ct_eq(presented.as_bytes())) {
                found = Some(k);
            }
        }
        found
    }
}

/// `<prefix><40 lowercase hex>` (E2B's key format is `e2b_<hex>`).
pub fn new_key(prefix: &str) -> String {
    use rand::RngCore;
    let mut b = [0u8; 20];
    rand::rng().fill_bytes(&mut b);
    format!("{prefix}{}", hex::encode(b))
}

/// A random URL-safe token (envd access tokens, traffic tokens).
pub fn new_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 24];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Constant-time string equality.
pub fn same(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// The provider directory under the Cua home: `$CUA_HOME/compat/<name>`.
pub fn provider_dir(name: &str) -> PathBuf {
    cua_home::cua_home().join("compat").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Processes that start together on a fresh directory agree on one key.
    #[test]
    fn a_first_start_race_ends_with_one_key() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("keys.json");
            let gate = std::sync::Barrier::new(8);
            let got: Vec<String> = std::thread::scope(|s| {
                let all: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            gate.wait();
                            Keys::load_or_create(&p, "e2b_").unwrap().keys[0]
                                .key
                                .clone()
                        })
                    })
                    .collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(got.iter().all(|k| *k == got[0]), "{got:?}");
        }
    }

    /// Keys that cannot be read are an error, not replaced by a new key.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_key_file_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("keys.json");
        let keys = Keys::load_or_create(&p, "e2b_").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&p).is_ok() {
            return; // root reads anything
        }
        assert!(Keys::load_or_create(&p, "e2b_").is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            Keys::load_or_create(&p, "e2b_").unwrap().keys,
            keys.keys,
            "the keys are still there"
        );
    }

    #[test]
    fn creates_one_key_in_e2b_format_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e2b/keys.json");
        let keys = Keys::load_or_create(&p, "e2b_").unwrap();
        assert_eq!(keys.keys.len(), 1);
        let k = &keys.keys[0].key;
        assert!(k.starts_with("e2b_") && k.len() == 44);
        assert!(k[4..].chars().all(|c| c.is_ascii_hexdigit()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Stable across loads.
        let again = Keys::load_or_create(&p, "e2b_").unwrap();
        assert_eq!(again.keys, keys.keys);
        assert!(again.find(k).is_some());
        assert!(again.find("e2b_0000").is_none());
    }

    #[test]
    fn an_empty_key_file_gets_a_default_key() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("keys.json");
        std::fs::write(&p, br#"{"keys": []}"#).unwrap();
        let keys = Keys::load_or_create(&p, "e2b_").unwrap();
        assert_eq!(keys.keys.len(), 1);
        assert_eq!(keys.keys[0].label, "default");
        assert!(keys.keys[0].key.starts_with("e2b_") && keys.keys[0].key.len() == 44);
        assert_eq!(Keys::load_or_create(&p, "e2b_").unwrap().keys, keys.keys);
    }
}
