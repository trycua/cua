// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows DPAPI-protected credential store and automatic fallback for
//! Windows Credential Manager.
//!
//! Windows Credential Manager (`CredWriteW` for `CRED_TYPE_GENERIC`) enforces
//! both a 2,560-byte per-entry cap (handled by [`crate::chunked`]) and a
//! per-user generic credential store ceiling in LSASS that fails writes with
//! Win32 error 8 (`ERROR_NOT_ENOUGH_MEMORY`) even for small payloads when the
//! generic store is crowded.
//!
//! This module provides an OS-protected store backed by Windows DPAPI
//! (`CryptProtectData` / `CryptUnprotectData`, current-user scope,
//! `CRYPTPROTECT_UI_FORBIDDEN`, entropy bound to `(service, account)`), stored
//! as opaque binary blobs under `<cua_home>/dpapi/`:
//!
//! - Same security boundary as Windows Credential Manager (encrypted to the
//!   signed-in Windows user account; zero plaintext ever written to disk).
//! - No per-entry 2,560-byte cap and no CredMan generic-store quota.
//! - Used automatically as a transparent fallback when Credential Manager
//!   refuses a write, and directly via `CUA_CREDENTIAL_STORE=dpapi`.
//!
//! The cryptographic backend ([`Dpapi`]) and primary vault ([`PrimaryVault`])
//! are traits so the entire fallback, anti-staleness, and error-handling logic
//! is unit-tested on every platform; Windows plugs in [`SystemDpapi`] and
//! Credential Manager.

use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};

/// File header identifying a version-1 Cua DPAPI credential blob.
const MAGIC: &[u8; 9] = b"CUADPAPI\x01";

/// Subdirectory under `<cua_home>` where DPAPI-protected blobs live.
pub(crate) const DPAPI_DIR_NAME: &str = "dpapi";

/// Current-user DPAPI encryption/decryption with caller-supplied entropy.
pub(crate) trait Dpapi {
    /// Encrypts `plain` for the current Windows user, bound to `entropy`.
    fn protect(&self, plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String>;
    /// Decrypts `blob` for the current Windows user, checking `entropy`.
    fn unprotect(&self, blob: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String>;
}

/// Real Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`, current-user
/// scope, `CRYPTPROTECT_UI_FORBIDDEN`).
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemDpapi;

#[cfg(target_os = "windows")]
impl Dpapi for SystemDpapi {
    fn protect(&self, plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        };
        let plain_len = u32::try_from(plain.len())
            .map_err(|_| "credential payload exceeds DPAPI size limit".to_string())?;
        let entropy_len = u32::try_from(entropy.len())
            .map_err(|_| "DPAPI entropy exceeds size limit".to_string())?;
        let input = CRYPT_INTEGER_BLOB {
            cbData: plain_len,
            // CryptProtectData rejects a NULL pbData with ERROR_INVALID_PARAMETER (87)
            // even when cbData == 0; Rust slice pointers are always non-null.
            pbData: plain.as_ptr() as *mut u8,
        };
        let ent = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: entropy.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // Non-sensitive wide description ("Cua credential\0").
        let descr: Vec<u16> = "Cua credential\0".encode_utf16().collect();
        // SAFETY: `input`, `ent`, and `descr` remain valid across the call;
        // `dwFlags` is `CRYPTPROTECT_UI_FORBIDDEN` only (never
        // `CRYPTPROTECT_LOCAL_MACHINE`, so protection stays current-user
        // scoped). On success `out.pbData` is freed with `LocalFree`.
        let ok = unsafe {
            CryptProtectData(
                &input,
                descr.as_ptr(),
                &ent,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(format!("CryptProtectData failed (Win32 error {code})"));
        }
        let data = if out.cbData == 0 || out.pbData.is_null() {
            Vec::new()
        } else {
            // SAFETY: on success `out.pbData` points to `out.cbData` readable bytes.
            unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec()
        };
        if !out.pbData.is_null() {
            unsafe { LocalFree(out.pbData as _) };
        }
        Ok(data)
    }

    fn unprotect(&self, blob: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        };
        use zeroize::Zeroize as _;

        let blob_len =
            u32::try_from(blob.len()).map_err(|_| "DPAPI blob exceeds size limit".to_string())?;
        let entropy_len = u32::try_from(entropy.len())
            .map_err(|_| "DPAPI entropy exceeds size limit".to_string())?;
        let input = CRYPT_INTEGER_BLOB {
            cbData: blob_len,
            pbData: blob.as_ptr() as *mut u8,
        };
        let ent = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: entropy.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` and `ent` remain valid across the call; on success
        // `out.pbData` is zeroized before calling `LocalFree`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &ent,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(format!("CryptUnprotectData failed (Win32 error {code})"));
        }
        let data = if out.cbData == 0 || out.pbData.is_null() {
            Vec::new()
        } else {
            // SAFETY: on success `out.pbData` owns `out.cbData` mutable bytes.
            let slice = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
            let copy = slice.to_vec();
            slice.zeroize();
            copy
        };
        if !out.pbData.is_null() {
            unsafe { LocalFree(out.pbData as _) };
        }
        Ok(data)
    }
}

/// Domain-separated DPAPI optional entropy binding each ciphertext to its
/// exact `(service, account)` pair.
fn entropy(service: &str, account: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + service.len() + account.len());
    out.extend_from_slice(b"ai.cua.auth.dpapi.v1\0");
    out.extend_from_slice(service.as_bytes());
    out.push(0);
    out.extend_from_slice(account.as_bytes());
    out
}

/// Deterministic, path-safe file location for `(service, account)` inside
/// `dir`: SHA-256 hex of `service\0account` with a `.dpapi` extension.
pub(crate) fn item_path(dir: &Path, service: &str, account: &str) -> PathBuf {
    let mut h = Sha256::new();
    h.update(service.as_bytes());
    h.update([0u8]);
    h.update(account.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(64 + 6);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex.push_str(".dpapi");
    dir.join(hex)
}

/// DPAPI-encrypted credential files under a directory.
#[derive(Clone, Debug)]
pub(crate) struct DpapiStore<D> {
    dir: PathBuf,
    dpapi: D,
}

impl<D> DpapiStore<D> {
    pub(crate) fn new(dir: PathBuf, dpapi: D) -> Self {
        Self { dir, dpapi }
    }

    pub(crate) fn exists(&self, service: &str, account: &str) -> bool {
        item_path(&self.dir, service, account).is_file()
    }

    /// Removes the DPAPI file for `(service, account)`; returns whether one
    /// existed.
    pub(crate) fn delete(&self, service: &str, account: &str) -> Result<bool, String> {
        let path = item_path(&self.dir, service, account);
        cua_home::guard_write(&path).map_err(|e| e.to_string())?;
        remove_with_retry(&path)
    }
}

impl<D: Dpapi> DpapiStore<D> {
    /// Reads and decrypts `(service, account)`; `Ok(None)` if absent.
    pub(crate) fn read(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let path = item_path(&self.dir, service, account);
        let raw = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("could not read Windows DPAPI store: {e}")),
        };
        let Some(cipher) = raw.strip_prefix(MAGIC) else {
            return Err("Windows DPAPI credential blob has an unrecognized format".into());
        };
        let plain = self.dpapi.unprotect(cipher, &entropy(service, account))?;
        match String::from_utf8(plain) {
            Ok(s) => Ok(Some(s)),
            Err(e) => {
                // Zeroize decrypted bytes before discarding.
                let mut bytes = e.into_bytes();
                for b in &mut bytes {
                    // Volatile write works without requiring zeroize on non-Windows.
                    unsafe { std::ptr::write_volatile(b, 0) };
                }
                Err("Windows DPAPI credential blob is not valid UTF-8".into())
            }
        }
    }

    /// Encrypts and atomically writes `(service, account)` under `self.dir`.
    pub(crate) fn write(&self, service: &str, account: &str, text: &str) -> Result<(), String> {
        let path = item_path(&self.dir, service, account);
        let cipher = self
            .dpapi
            .protect(text.as_bytes(), &entropy(service, account))?;
        let mut out = Vec::with_capacity(MAGIC.len() + cipher.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&cipher);
        crate::write_private(&path, &out)
            .map_err(|e| format!("could not write Windows DPAPI store: {e}"))
    }
}

/// Removes `path`, briefly retrying transient Windows sharing violations.
fn remove_with_retry(path: &Path) -> Result<bool, String> {
    #[cfg(windows)]
    {
        for attempt in 0..5u64 {
            match std::fs::remove_file(path) {
                Ok(()) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) if attempt < 4 && matches!(e.raw_os_error(), Some(5 | 32)) => {
                    std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1)));
                }
                Err(e) => return Err(format!("could not remove Windows DPAPI entry: {e}")),
            }
        }
        unreachable!()
    }
    #[cfg(not(windows))]
    {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("could not remove Windows DPAPI entry: {e}")),
        }
    }
}

/// The primary OS credential vault (Windows Credential Manager).
pub(crate) trait PrimaryVault {
    type Err: std::fmt::Display;
    fn read(&self, service: &str, account: &str) -> Result<Option<String>, Self::Err>;
    fn write(&self, service: &str, account: &str, text: &str) -> Result<(), Self::Err>;
    /// Deletes the entry; returns whether one existed.
    fn delete(&self, service: &str, account: &str) -> Result<bool, Self::Err>;
    /// Win32 error code for non-sensitive structured diagnostics, if known.
    fn win32_code(&self, _err: &Self::Err) -> Option<u32> {
        None
    }
}

/// Extracts the Win32 error code from `keyring`'s Windows error display text
/// (non-sensitive; never inspects credential contents).
pub(crate) fn parse_win32_error_code(message: &str) -> Option<u32> {
    if let Some((_, rest)) = message.rsplit_once("Windows error code ") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        return digits.parse().ok();
    }
    if message.contains("ERROR_NO_SUCH_LOGON_SESSION") {
        return Some(1312);
    }
    if message.contains("ERROR_BAD_USERNAME") {
        return Some(2202);
    }
    if message.contains("ERROR_INVALID_FLAGS") {
        return Some(1004);
    }
    if message.contains("ERROR_INVALID_PARAMETER") {
        return Some(87);
    }
    if message.contains("ERROR_NOT_FOUND") {
        return Some(1168);
    }
    None
}

/// Two-tier Windows credential vault: primary (Windows Credential Manager)
/// with automatic OS-protected fallback ([`DpapiStore`]) when the primary
/// refuses writes.
///
/// Invariants:
/// - A successful primary write clears any DPAPI fallback copy so the primary
///   remains the single source of truth when healthy.
/// - A failed primary write transparently writes to the DPAPI fallback and
///   best-effort removes any older primary entry, preventing stale-token reads
///   (critical for OAuth refresh-token rotation).
/// - Reads check the DPAPI fallback first, then the primary. Whenever a DPAPI
///   copy exists, it was written after a primary failure and is strictly newer
///   than anything remaining in the primary.
/// - Deletes remove from both stores and return whether either held an entry.
pub(crate) struct FallbackVault<P, D> {
    primary: P,
    fallback: DpapiStore<D>,
}

impl<P, D> FallbackVault<P, D> {
    pub(crate) fn new(primary: P, fallback: DpapiStore<D>) -> Self {
        Self { primary, fallback }
    }

    pub(crate) fn has_fallback_entry(&self, service: &str, account: &str) -> bool {
        self.fallback.exists(service, account)
    }
}

impl<P: PrimaryVault, D: Dpapi> FallbackVault<P, D> {
    pub(crate) fn read(&self, service: &str, account: &str) -> crate::Result<Option<String>> {
        if let Some(text) = self
            .fallback
            .read(service, account)
            .map_err(crate::Error::Store)?
        {
            return Ok(Some(text));
        }
        self.primary
            .read(service, account)
            .map_err(crate::store_err)
    }

    pub(crate) fn write(&self, service: &str, account: &str, text: &str) -> crate::Result<()> {
        match self.primary.write(service, account, text) {
            Ok(()) => {
                // Remove any older DPAPI fallback copy so future reads never
                // see stale credentials ahead of the fresh primary write.
                self.fallback
                    .delete(service, account)
                    .map_err(|e| {
                        crate::Error::Store(format!(
                            "saved credential to Windows Credential Manager, but could not remove older Windows DPAPI copy: {e}"
                        ))
                    })?;
                Ok(())
            }
            Err(primary_err) => {
                let win32_error = self.primary.win32_code(&primary_err);
                tracing::warn!(
                    target: "cua_auth::windows_store",
                    event = "credman_write_fallback_dpapi",
                    service,
                    account,
                    win32_error,
                    error = %primary_err,
                    "Windows Credential Manager refused write; falling back to Windows DPAPI store"
                );
                match self.fallback.write(service, account, text) {
                    Ok(()) => {
                        // Best-effort cleanup of any older Credential Manager
                        // entry so no stale copy lingers.
                        let _ = self.primary.delete(service, account);
                        Ok(())
                    }
                    Err(dpapi_err) => {
                        tracing::error!(
                            target: "cua_auth::windows_store",
                            event = "dpapi_write_failed",
                            service,
                            account,
                            win32_error,
                            credman_error = %primary_err,
                            dpapi_error = %dpapi_err,
                            "Both Windows Credential Manager and Windows DPAPI store refused write"
                        );
                        Err(crate::Error::Store(format!(
                            "Windows Credential Manager write failed ({primary_err}); Windows DPAPI fallback failed ({dpapi_err})"
                        )))
                    }
                }
            }
        }
    }

    pub(crate) fn delete(&self, service: &str, account: &str) -> crate::Result<bool> {
        let fallback_existed = self
            .fallback
            .delete(service, account)
            .map_err(crate::Error::Store)?;
        match self.primary.delete(service, account) {
            Ok(primary_existed) => Ok(fallback_existed || primary_existed),
            Err(primary_err) => {
                // If the live entry was in DPAPI (and just deleted) and
                // Credential Manager does not hold a readable copy, allow
                // sign-out to complete rather than trapping the user.
                if fallback_existed && !matches!(self.primary.read(service, account), Ok(Some(_))) {
                    tracing::warn!(
                        target: "cua_auth::windows_store",
                        event = "credman_delete_failed_after_dpapi_delete",
                        service,
                        account,
                        win32_error = self.primary.win32_code(&primary_err),
                        error = %primary_err,
                        "Removed Windows DPAPI credential; ignoring Credential Manager delete error because no readable CredMan copy exists"
                    );
                    return Ok(true);
                }
                Err(crate::store_err(primary_err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// Reversible XOR DPAPI stand-in that binds ciphertext to `entropy` so
    /// cross-platform unit tests exercise encryption, tamper detection, and
    /// entropy isolation.
    #[derive(Clone, Copy, Default)]
    struct FakeDpapi {
        fail_protect: bool,
        fail_unprotect: bool,
    }

    impl Dpapi for FakeDpapi {
        fn protect(&self, plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
            if self.fail_protect {
                return Err("CryptProtectData failed (Win32 error 5)".into());
            }
            let tag = Sha256::digest([b"fake-dpapi:".as_slice(), entropy, b":", plain].concat());
            let mut out = Vec::with_capacity(32 + plain.len());
            out.extend_from_slice(&tag);
            for (i, &b) in plain.iter().enumerate() {
                let k = tag[i % tag.len()];
                out.push(b ^ k ^ 0x5a);
            }
            Ok(out)
        }

        fn unprotect(&self, blob: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
            if self.fail_unprotect {
                return Err("CryptUnprotectData failed (Win32 error 13)".into());
            }
            if blob.len() < 32 {
                return Err("CryptUnprotectData failed (Win32 error 13)".into());
            }
            let (tag, body) = blob.split_at(32);
            let mut plain = Vec::with_capacity(body.len());
            for (i, &b) in body.iter().enumerate() {
                let k = tag[i % tag.len()];
                plain.push(b ^ k ^ 0x5a);
            }
            let expected =
                Sha256::digest([b"fake-dpapi:".as_slice(), entropy, b":", &plain].concat());
            if expected.as_slice() != tag {
                return Err("CryptUnprotectData failed (Win32 error 13)".into());
            }
            Ok(plain)
        }
    }

    #[derive(Default)]
    struct FakePrimary {
        items: RefCell<BTreeMap<(String, String), String>>,
        fail_write: RefCell<Option<String>>,
        fail_read: RefCell<Option<String>>,
        fail_delete: RefCell<Option<String>>,
    }

    impl FakePrimary {
        fn with_error_not_enough_memory() -> Self {
            Self {
                fail_write: RefCell::new(Some(
                    "Platform secure storage failure: Windows error code 8".into(),
                )),
                ..Default::default()
            }
        }
    }

    impl PrimaryVault for FakePrimary {
        type Err = String;

        fn read(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            if let Some(err) = self.fail_read.borrow().clone() {
                return Err(err);
            }
            Ok(self
                .items
                .borrow()
                .get(&(service.to_string(), account.to_string()))
                .cloned())
        }

        fn write(&self, service: &str, account: &str, text: &str) -> Result<(), String> {
            if let Some(err) = self.fail_write.borrow().clone() {
                return Err(err);
            }
            self.items
                .borrow_mut()
                .insert((service.to_string(), account.to_string()), text.to_string());
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<bool, String> {
            if let Some(err) = self.fail_delete.borrow().clone() {
                return Err(err);
            }
            Ok(self
                .items
                .borrow_mut()
                .remove(&(service.to_string(), account.to_string()))
                .is_some())
        }

        fn win32_code(&self, err: &String) -> Option<u32> {
            parse_win32_error_code(err)
        }
    }

    #[test]
    fn parses_win32_error_codes_without_secrets() {
        assert_eq!(
            parse_win32_error_code("Platform secure storage failure: Windows error code 8"),
            Some(8)
        );
        assert_eq!(
            parse_win32_error_code(
                "Couldn't access platform secure storage: Windows ERROR_NO_SUCH_LOGON_SESSION"
            ),
            Some(1312)
        );
        assert_eq!(parse_win32_error_code("unrelated"), None);
    }

    #[test]
    fn dpapi_store_encrypts_at_rest_and_binds_to_service_and_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiStore::new(dir.path().join("dpapi"), FakeDpapi::default());
        let secret = r#"{"access_token":"super-secret-access-token","refresh_token":"rt-secret"}"#;
        store.write("ai.cua.session", "cua-cli", secret).unwrap();
        assert!(store.exists("ai.cua.session", "cua-cli"));
        assert!(!store.exists("ai.cua.session.staging", "cua-cli"));

        // On-disk bytes carry the version header and contain zero plaintext.
        let path = item_path(&dir.path().join("dpapi"), "ai.cua.session", "cua-cli");
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(MAGIC));
        let text_lossy = String::from_utf8_lossy(&raw);
        assert!(!text_lossy.contains("super-secret-access-token"));
        assert!(!text_lossy.contains("rt-secret"));

        // Re-opening reads the exact value back.
        let reopened = DpapiStore::new(dir.path().join("dpapi"), FakeDpapi::default());
        assert_eq!(
            reopened
                .read("ai.cua.session", "cua-cli")
                .unwrap()
                .as_deref(),
            Some(secret)
        );

        // Copying the blob to another service/account slot fails decryption
        // because entropy is bound to (service, account).
        let other = item_path(
            &dir.path().join("dpapi"),
            "ai.cua.session.staging",
            "cua-cli",
        );
        std::fs::copy(&path, &other).unwrap();
        assert!(reopened.read("ai.cua.session.staging", "cua-cli").is_err());

        // Tampering a single ciphertext byte is rejected.
        let mut tampered = raw.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        std::fs::write(&path, &tampered).unwrap();
        assert!(reopened.read("ai.cua.session", "cua-cli").is_err());

        // Deleting removes the file.
        assert!(reopened.delete("ai.cua.session", "cua-cli").unwrap());
        assert!(!reopened.delete("ai.cua.session", "cua-cli").unwrap());
        assert_eq!(reopened.read("ai.cua.session", "cua-cli").unwrap(), None);
    }

    #[test]
    fn fallback_vault_recovers_from_credman_error_8_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let dpapi_dir = dir.path().join("dpapi");
        let payload = "x".repeat(4000); // larger than CredMan's 2,560-byte cap

        {
            let vault = FallbackVault::new(
                FakePrimary::with_error_not_enough_memory(),
                DpapiStore::new(dpapi_dir.clone(), FakeDpapi::default()),
            );
            vault.write("ai.cua.session", "cua-cli", &payload).unwrap();
            assert!(vault.has_fallback_entry("ai.cua.session", "cua-cli"));
            assert_eq!(
                vault.read("ai.cua.session", "cua-cli").unwrap().as_deref(),
                Some(payload.as_str())
            );
        }

        // Fresh process / reopened app reads the persisted session back.
        let reopened = FallbackVault::new(
            FakePrimary::with_error_not_enough_memory(),
            DpapiStore::new(dpapi_dir, FakeDpapi::default()),
        );
        assert_eq!(
            reopened
                .read("ai.cua.session", "cua-cli")
                .unwrap()
                .as_deref(),
            Some(payload.as_str())
        );

        // Sign-out clears the fallback cleanly.
        assert!(reopened.delete("ai.cua.session", "cua-cli").unwrap());
        assert!(!reopened.has_fallback_entry("ai.cua.session", "cua-cli"));
        assert_eq!(reopened.read("ai.cua.session", "cua-cli").unwrap(), None);
    }

    #[test]
    fn rotated_token_in_dpapi_wins_over_stale_credman_and_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let dpapi_dir = dir.path().join("dpapi");
        let primary = FakePrimary::default();
        primary
            .write("ai.cua.session", "cua-cli", "stale-rt-1")
            .unwrap();
        // CredMan fills up and refuses further writes (and even refuses deletes).
        *primary.fail_write.borrow_mut() =
            Some("Platform secure storage failure: Windows error code 8".into());
        *primary.fail_delete.borrow_mut() =
            Some("Platform secure storage failure: Windows error code 8".into());

        let vault = FallbackVault::new(
            primary,
            DpapiStore::new(dpapi_dir.clone(), FakeDpapi::default()),
        );
        // Writing the rotated token succeeds via DPAPI.
        vault
            .write("ai.cua.session", "cua-cli", "fresh-rt-2")
            .unwrap();
        // Reads check DPAPI first, so the stale CredMan copy is never returned.
        assert_eq!(
            vault.read("ai.cua.session", "cua-cli").unwrap().as_deref(),
            Some("fresh-rt-2")
        );

        // Once CredMan becomes healthy again, the next write returns to CredMan
        // and deletes the DPAPI fallback copy.
        *vault.primary.fail_write.borrow_mut() = None;
        *vault.primary.fail_delete.borrow_mut() = None;
        vault
            .write("ai.cua.session", "cua-cli", "recovered-rt-3")
            .unwrap();
        assert!(!vault.has_fallback_entry("ai.cua.session", "cua-cli"));
        assert_eq!(
            vault.read("ai.cua.session", "cua-cli").unwrap().as_deref(),
            Some("recovered-rt-3")
        );
        assert_eq!(
            vault
                .primary
                .read("ai.cua.session", "cua-cli")
                .unwrap()
                .as_deref(),
            Some("recovered-rt-3")
        );
    }

    #[test]
    fn healthy_credman_never_writes_dpapi() {
        let dir = tempfile::tempdir().unwrap();
        let dpapi_dir = dir.path().join("dpapi");
        let vault = FallbackVault::new(
            FakePrimary::default(),
            DpapiStore::new(dpapi_dir.clone(), FakeDpapi::default()),
        );
        vault.write("ai.cua.session", "cua-cli", "v1").unwrap();
        assert!(!vault.has_fallback_entry("ai.cua.session", "cua-cli"));
        assert!(!dpapi_dir.exists());
        assert_eq!(
            vault.read("ai.cua.session", "cua-cli").unwrap().as_deref(),
            Some("v1")
        );
    }

    #[test]
    fn when_both_credman_and_dpapi_fail_error_names_both() {
        let dir = tempfile::tempdir().unwrap();
        let vault = FallbackVault::new(
            FakePrimary::with_error_not_enough_memory(),
            DpapiStore::new(
                dir.path().join("dpapi"),
                FakeDpapi {
                    fail_protect: true,
                    fail_unprotect: false,
                },
            ),
        );
        let err = vault
            .write("ai.cua.session", "cua-cli", "secret")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Windows error code 8"), "{msg}");
        assert!(msg.contains("CryptProtectData failed"), "{msg}");
        assert!(!msg.contains("secret"), "{msg}");
    }

    #[test]
    fn delete_succeeds_after_dpapi_removal_when_credman_is_empty_and_refuses_delete() {
        let dir = tempfile::tempdir().unwrap();
        let primary = FakePrimary::with_error_not_enough_memory();
        *primary.fail_delete.borrow_mut() =
            Some("Platform secure storage failure: Windows error code 8".into());
        let vault = FallbackVault::new(
            primary,
            DpapiStore::new(dir.path().join("dpapi"), FakeDpapi::default()),
        );
        vault.write("ai.cua.session", "cua-cli", "sess").unwrap();
        assert!(vault.delete("ai.cua.session", "cua-cli").unwrap());
        assert_eq!(vault.read("ai.cua.session", "cua-cli").unwrap(), None);
    }

    /// Real Windows DPAPI round-trip: `CryptProtectData` + `CryptUnprotectData`
    /// in current-user scope with entropy binding and tamper rejection.
    #[cfg(target_os = "windows")]
    #[test]
    fn system_dpapi_round_trips_and_enforces_entropy_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiStore::new(dir.path().join("dpapi"), SystemDpapi);

        // Session-sized payload (~4 KiB, well above CredMan's 2,560-byte cap).
        let big = format!(
            r#"{{"access_token":"{}","refresh_token":"{}","id_token":"{}"}}"#,
            "a".repeat(1600),
            "r".repeat(1200),
            "i".repeat(1200),
        );
        store.write("ai.cua.session", "cua-cli", &big).unwrap();
        let path = item_path(&dir.path().join("dpapi"), "ai.cua.session", "cua-cli");
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(MAGIC));
        assert!(
            !String::from_utf8_lossy(&raw).contains(&"a".repeat(64)),
            "DPAPI blob must not contain plaintext token material"
        );
        assert_eq!(
            store.read("ai.cua.session", "cua-cli").unwrap().as_deref(),
            Some(big.as_str())
        );

        // Empty payload round-trips too.
        store.write("ai.cua.session", "cua-cli.empty", "").unwrap();
        assert_eq!(
            store
                .read("ai.cua.session", "cua-cli.empty")
                .unwrap()
                .as_deref(),
            Some("")
        );

        // Entropy mismatch rejects decryption under a different (service, account).
        let other = item_path(
            &dir.path().join("dpapi"),
            "ai.cua.session.staging",
            "cua-cli",
        );
        std::fs::copy(&path, &other).unwrap();
        assert!(store.read("ai.cua.session.staging", "cua-cli").is_err());

        // Single-bit ciphertext tamper is rejected by DPAPI integrity check.
        let mut tampered = raw;
        let idx = tampered.len() - 1;
        tampered[idx] ^= 0x01;
        std::fs::write(&path, &tampered).unwrap();
        assert!(store.read("ai.cua.session", "cua-cli").is_err());

        assert!(store.delete("ai.cua.session", "cua-cli").unwrap());
        assert!(store.delete("ai.cua.session", "cua-cli.empty").unwrap());
    }

    /// Real Windows end-to-end simulation of the CredMan Win32 error 8
    /// (`ERROR_NOT_ENOUGH_MEMORY`) bug falling back to real `SystemDpapi`.
    #[cfg(target_os = "windows")]
    #[test]
    fn credman_error_8_falls_back_to_real_windows_dpapi() {
        let dir = tempfile::tempdir().unwrap();
        let dpapi_dir = dir.path().join("dpapi");
        let secret = format!(
            r#"{{"access_token":"{}","refresh_token":"rt-win-8"}}"#,
            "t".repeat(3800)
        );

        let vault = FallbackVault::new(
            FakePrimary::with_error_not_enough_memory(),
            DpapiStore::new(dpapi_dir.clone(), SystemDpapi),
        );
        vault.write("ai.cua.session", "cua-cli", &secret).unwrap();
        assert!(vault.has_fallback_entry("ai.cua.session", "cua-cli"));

        // Reopen with a new handle and read back.
        let reopened = FallbackVault::new(
            FakePrimary::with_error_not_enough_memory(),
            DpapiStore::new(dpapi_dir, SystemDpapi),
        );
        assert_eq!(
            reopened
                .read("ai.cua.session", "cua-cli")
                .unwrap()
                .as_deref(),
            Some(secret.as_str())
        );
        assert!(reopened.delete("ai.cua.session", "cua-cli").unwrap());
    }
}
