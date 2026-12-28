// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows DPAPI for Chromium's `Local State` key, behind a trait so every
//! caller is testable on any platform.
//!
//! Chromium (components/os_crypt, `DecryptStringWithDPAPI` /
//! `EncryptStringWithDPAPI`) wraps its random 32-byte AES-256-GCM key with
//! `CryptProtectData` in the user's scope and stores it in `Local State`
//! (`os_crypt.encrypted_key`, base64 of `"DPAPI"` + the blob). [`SystemDpapi`]
//! is the real thing on Windows (`cfg(windows)`); everywhere else it refuses.
//! [`Local State`](local_state_key) reading and the key bookkeeping around it
//! are plain code.

use std::io::Read as _;
use std::path::Path;

use cua_teleport_bundle::chromium_crypto::gcm;
use zeroize::Zeroizing;

/// DPAPI, user scope, no entropy.
pub trait Dpapi: Send + Sync {
    /// `CryptUnprotectData`.
    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, String>;
    /// `CryptProtectData`.
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, String>;
}

/// The operating system's DPAPI (Windows only).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemDpapi;

/// `data` as the blob a DPAPI call reads.
#[cfg(windows)]
fn input(
    data: &[u8],
) -> Result<windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB, String> {
    Ok(
        windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len()).map_err(|_| "too large for DPAPI".to_string())?,
            pbData: data.as_ptr() as *mut u8,
        },
    )
}

/// Copies what a DPAPI call returned, then blanks and frees its buffer.
///
/// # Safety
///
/// `out` must be what a successful call wrote, and must not be used again.
#[cfg(windows)]
unsafe fn take_output(
    out: windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB,
) -> Zeroizing<Vec<u8>> {
    use zeroize::Zeroize as _;
    if out.pbData.is_null() {
        return Zeroizing::default();
    }
    // SAFETY: on success `pbData` points at `cbData` bytes that are ours
    // until `LocalFree`.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let data = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        data
    }
}

#[cfg(windows)]
impl Dpapi for SystemDpapi {
    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};
        let input = input(blob)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` borrows `blob` for the call; `out` is written by the
        // API and freed by `take_output`.
        unsafe {
            if CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut out,
            ) == 0
            {
                return Err(
                    "CryptUnprotectData failed (a different Windows user or computer?)".into(),
                );
            }
            Ok(take_output(out))
        }
    }

    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, String> {
        use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData};
        let input = input(plain)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as in `unprotect`.
        unsafe {
            if CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut out,
            ) == 0
            {
                return Err("CryptProtectData failed".into());
            }
            Ok(take_output(out).to_vec())
        }
    }
}

#[cfg(not(windows))]
impl Dpapi for SystemDpapi {
    fn unprotect(&self, _blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        Err("DPAPI is only available on Windows".into())
    }
    fn protect(&self, _plain: &[u8]) -> Result<Vec<u8>, String> {
        Err("DPAPI is only available on Windows".into())
    }
}

/// The largest `Local State` read. A browser's is a few MiB at most.
const MAX_LOCAL_STATE_BYTES: u64 = 64 * 1024 * 1024;

/// The `Local State` file's bytes, or `None` when there is none. A symlink or
/// anything else that is not a file is an error.
fn read_local_state(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let fail = |e: std::io::Error| format!("reading {}: {e}", path.display());
    let file = match crate::env::open_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other.map_err(fail)?,
    };
    let mut json = Vec::new();
    file.take(MAX_LOCAL_STATE_BYTES + 1)
        .read_to_end(&mut json)
        .map_err(fail)?;
    if json.len() as u64 > MAX_LOCAL_STATE_BYTES {
        return Err(format!("{} is too large", path.display()));
    }
    Ok(Some(json))
}

/// The AES-256-GCM key a `Local State` file holds, unwrapped with `dpapi`.
pub fn local_state_key(
    local_state: &Path,
    dpapi: &dyn Dpapi,
) -> Result<Zeroizing<[u8; gcm::KEY_LEN]>, String> {
    let json = read_local_state(local_state)?
        .ok_or_else(|| format!("{} does not exist", local_state.display()))?;
    unwrap_key(&json, dpapi)
}

fn unwrap_key(json: &[u8], dpapi: &dyn Dpapi) -> Result<Zeroizing<[u8; gcm::KEY_LEN]>, String> {
    let enc = gcm::encrypted_key_of(json)
        .ok_or_else(|| "Local State has no os_crypt.encrypted_key".to_string())?;
    let blob = gcm::dpapi_blob(&enc).map_err(|e| e.to_string())?;
    let key = dpapi.unprotect(&blob)?;
    let key: [u8; gcm::KEY_LEN] = key
        .as_slice()
        .try_into()
        .map_err(|_| "the Local State key is not 32 bytes".to_string())?;
    Ok(Zeroizing::new(key))
}

/// The destination's key: the one its `Local State` already holds, or a fresh
/// random one wrapped with `dpapi` and written into `Local State` (creating
/// the file, keeping every other field of an existing one). A `Local State`
/// that cannot be read is left as it is, and is an error. Returns the key and
/// whether it was created.
pub fn ensure_local_state_key(
    local_state: &Path,
    dpapi: &dyn Dpapi,
    random: [u8; gcm::KEY_LEN],
) -> Result<(Zeroizing<[u8; gcm::KEY_LEN]>, bool), String> {
    // An empty file is what a browser stopped at its first write leaves.
    let json = read_local_state(local_state)?.filter(|b| !b.iter().all(u8::is_ascii_whitespace));
    let mut doc = match &json {
        Some(json) if gcm::encrypted_key_of(json).is_some() => {
            return Ok((unwrap_key(json, dpapi)?, false));
        }
        Some(json) => serde_json::from_slice(json).map_err(|e| {
            format!(
                "{} is not valid JSON (line {}); it was left as it is",
                local_state.display(),
                e.line()
            )
        })?,
        None => serde_json::json!({}),
    };
    let blob = dpapi.protect(&random)?;
    doc.as_object_mut()
        .map(|o| o.entry("os_crypt").or_insert_with(|| serde_json::json!({})))
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| {
            format!(
                "{} is not a browser's Local State; it was left as it is",
                local_state.display()
            )
        })?
        .insert(
            "encrypted_key".into(),
            gcm::encrypted_key_value(&blob).into(),
        );
    let doc = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    if let Some(dir) = local_state.parent() {
        cua_home::create_private_dir(dir).map_err(|e| e.to_string())?;
    }
    cua_home::write_private(local_state, &doc).map_err(|e| e.to_string())?;
    Ok((Zeroizing::new(random), true))
}

/// A DPAPI stand-in for tests on every platform: "protection" is a reversible
/// XOR with a fixed pad, enough to prove the callers wrap and unwrap.
#[derive(Clone, Copy, Debug, Default)]
pub struct FakeDpapi;

impl Dpapi for FakeDpapi {
    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        let body = blob.strip_prefix(b"FAKE").ok_or("not a fake DPAPI blob")?;
        Ok(Zeroizing::new(body.iter().map(|b| b ^ 0x5a).collect()))
    }
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = b"FAKE".to_vec();
        out.extend(plain.iter().map(|b| b ^ 0x5a));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_state_key_unwraps_and_a_missing_one_is_created_keeping_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let ls = dir.path().join("Local State");
        std::fs::write(&ls, br#"{"profile":{"last_used":"Default"}}"#).unwrap();
        assert!(local_state_key(&ls, &FakeDpapi).is_err());
        let (key, created) = ensure_local_state_key(&ls, &FakeDpapi, [9u8; 32]).unwrap();
        assert!(created && *key == [9u8; 32]);
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&ls).unwrap()).unwrap();
        assert_eq!(doc["profile"]["last_used"], "Default", "the rest is kept");
        assert_eq!(*local_state_key(&ls, &FakeDpapi).unwrap(), [9u8; 32]);
        // An existing key is reused, never replaced.
        let (again, created) = ensure_local_state_key(&ls, &FakeDpapi, [1u8; 32]).unwrap();
        assert!(!created && *again == [9u8; 32]);
        // No Local State at all: created from scratch.
        let fresh = dir.path().join("new/Local State");
        assert!(
            ensure_local_state_key(&fresh, &FakeDpapi, [4u8; 32])
                .unwrap()
                .1
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_system_dpapi_refuses_off_windows() {
        assert!(SystemDpapi.unprotect(b"x").is_err());
    }

    /// Windows CI: the real DPAPI round trip (user scope).
    #[cfg(windows)]
    #[test]
    fn the_system_dpapi_round_trips_on_windows() {
        let blob = SystemDpapi
            .protect(b"0123456789abcdef0123456789abcdef")
            .unwrap();
        assert_ne!(&blob[..], b"0123456789abcdef0123456789abcdef");
        let plain = SystemDpapi.unprotect(&blob).unwrap();
        assert_eq!(&**plain, b"0123456789abcdef0123456789abcdef");
        assert!(SystemDpapi.unprotect(b"not a blob").is_err());
    }
}
