// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The reserved `keychain.json` bundle entry.
//!
//! Chromium/Electron apps (Chrome, Slack, Discord, …) encrypt their local
//! cookies and auth tokens with an app-specific **"Safe Storage"** key held in
//! the macOS login Keychain, and some apps keep their auth token there too. A
//! teleport that preserves the login therefore carries those items: the sender
//! reads them (`cua_teleport::keychain`), packs them into [`KEYCHAIN_ENTRY`]
//! with [`serialize`], and the receiver parses them with [`parse`] and
//! installs them in the destination Keychain (`cua_spacesd_teleport::keychain`).
//! This module is only the wire format.

use serde::{Deserialize, Serialize};

/// One generic-password Keychain item (service + account + secret bytes).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeychainItem {
    pub service: String,
    #[serde(default)]
    pub account: String,
    /// The raw secret, base64-encoded on the wire so arbitrary bytes survive.
    #[serde(with = "b64")]
    pub secret: Vec<u8>,
    /// Destination app bundle to TRUST for this item (e.g.
    /// "/Applications/Unity Hub.app"). Installed with `-T <app>` so that exact
    /// app reads it silently — items added by the `security` tool are otherwise
    /// not in the app's ACL, so the app hits an "allow access?" prompt even in
    /// an unlocked keychain. `None` falls back to `-A` (all apps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_app: Option<String>,
}

impl std::fmt::Debug for KeychainItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeychainItem")
            .field("service", &self.service)
            .field("account", &self.account)
            .field("secret", &format_args!("<redacted>"))
            .field("trust_app", &self.trust_app)
            .finish()
    }
}

/// The reserved bundle entry a provider packs Keychain items into. Import
/// recognizes this path and installs the items instead of writing a file.
pub const KEYCHAIN_ENTRY: &str = "keychain.json";

/// Serialize Keychain items for the [`KEYCHAIN_ENTRY`] bundle entry.
pub fn serialize(items: &[KeychainItem]) -> Vec<u8> {
    serde_json::to_vec(items).unwrap_or_else(|_| b"[]".to_vec())
}

/// Parse a [`KEYCHAIN_ENTRY`] payload. Malformed input yields no items (the
/// receiver installs what it can; a garbled entry installs nothing).
pub fn parse(bytes: &[u8]) -> Vec<KeychainItem> {
    serde_json::from_slice(bytes).unwrap_or_default()
}

/// base64 (de)serialization for the secret field.
pub(crate) mod b64 {
    use base64::Engine as _;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    use serde::{Deserialize, Deserializer, Serializer};

    /// Standard base64, written with its padding and read with or without it.
    const B64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );

    pub fn encode(bytes: &[u8]) -> String {
        B64.encode(bytes)
    }

    /// The bytes of `text`, whitespace ignored; `None` when it is not base64.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let clean: Vec<u8> = text.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        B64.decode(clean).ok()
    }

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        decode(&text).ok_or_else(|| serde::de::Error::custom("invalid base64 secret"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A secret is the bytes it was or refused, never other bytes.
    #[test]
    fn base64_without_padding_gains_no_bytes_and_stray_padding_is_refused() {
        for (text, want) in [("QQ==", "A"), ("QQ", "A"), ("QUI", "AB"), ("QU\nJD", "ABC")] {
            assert_eq!(
                b64::decode(text).as_deref(),
                Some(want.as_bytes()),
                "{text:?}"
            );
        }
        for text in ["Q", "=QQQ", "Q=Q=", "QQ==QUJD", "===="] {
            assert_eq!(b64::decode(text), None, "{text:?}");
        }
    }

    #[test]
    fn round_trips_items_through_serialize() {
        let items = vec![
            KeychainItem {
                service: "Slack Safe Storage".into(),
                account: "Slack Key".into(),
                secret: vec![0, 1, 2, 250, 255, b'A'],
                trust_app: None,
            },
            KeychainItem {
                service: "Discord Safe Storage".into(),
                account: "Discord Key".into(),
                secret: b"v10-some-base64-ish==".to_vec(),
                trust_app: Some("/Applications/Discord.app".into()),
            },
        ];
        assert_eq!(parse(&serialize(&items)), items);
    }

    #[test]
    fn garbage_parses_as_no_items() {
        assert!(parse(b"not json").is_empty());
        assert!(parse(b"[]").is_empty());
    }

    #[test]
    fn base64_handles_all_pad_lengths() {
        for raw in [&b""[..], b"f", b"fo", b"foo", b"foob", b"\x00\xff\x10"] {
            let enc = b64::encode(raw);
            assert_eq!(b64::decode(&enc).as_deref(), Some(raw), "roundtrip {raw:?}");
        }
    }
}
