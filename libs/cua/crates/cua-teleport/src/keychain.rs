// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS Keychain *reads* for session teleport (sender side).
//!
//! Chromium/Electron apps (Chrome, Slack, Discord, …) encrypt their local
//! cookies and auth tokens with an app-specific **"Safe Storage"** key held in
//! the login Keychain (`<App> Safe Storage`). Copying the profile files alone
//! lands an *encrypted* session the destination cannot read — so a teleport
//! that preserves the login must also carry that Keychain key.
//!
//! [`probe_generic`] extracts a generic-password item on the source (macOS
//! only, through the injected [`HostEffects`]); providers pack the items into
//! the reserved [`KEYCHAIN_ENTRY`] with [`serialize`]; the receiver
//! (`cua-spacesd-teleport`) installs them. Non-macOS hosts read nothing.

pub use cua_teleport_bundle::keychain::{KEYCHAIN_ENTRY, KeychainItem, serialize};

use crate::host::{EffectKind, HostCommand, HostEffects};

/// Why a declared Keychain service produced no item, so a caller can tell
/// "this host simply has no such item" from "the secret is here but macOS
/// would not hand it over".
///
/// The distinction matters: an app whose auth token is silently left behind
/// arrives on the destination looking signed in (its profile and account
/// database transferred) while being unable to authenticate — Unity Hub lands
/// with its account row present but no license, which reads as a broken image
/// rather than a skipped credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeychainRead {
    /// The secret was read and can be carried.
    Read(KeychainItem),
    /// No item with this service exists on this host.
    Absent,
    /// The item exists, but its value could not be read — the authorization
    /// dialog was denied, ignored, or timed out. Approving it once (choosing
    /// "Always Allow") adds this tool to the item's ACL so later reads are
    /// silent.
    Unreadable,
}

/// Read a generic-password secret from the login Keychain. Returns `None` off
/// macOS, when the item is absent, or when a Keychain prompt is denied — use
/// [`probe_generic`] when you need to tell those apart. When
/// `account` is `None` the first item matching `service` is returned and its
/// real account is captured from the item's attributes (Chromium Safe Storage
/// items use varied accounts — e.g. "Slack Key", "Chrome" — that the
/// destination must reinstall under).
pub fn read_generic(
    host: &dyn HostEffects,
    service: &str,
    account: Option<&str>,
) -> Option<KeychainItem> {
    match probe_generic(host, service, account) {
        KeychainRead::Read(item) => Some(item),
        _ => None,
    }
}

/// Like [`read_generic`], but reports *why* nothing came back so callers can
/// warn about a credential that exists yet could not be carried.
pub fn probe_generic(host: &dyn HostEffects, service: &str, account: Option<&str>) -> KeychainRead {
    #[cfg(target_os = "macos")]
    {
        // Resolve the account first when not given, by parsing the item's
        // attribute dump (`"acct"<blob>="..."`).
        let resolved_account = match account {
            Some(acct) => acct.to_string(),
            None => account_for_service(host, service).unwrap_or_default(),
        };

        // Whether the item exists at all is answerable without authorization
        // (attributes are readable; only the secret is gated), so probe that
        // first to tell Absent from Unreadable.
        let exists = account_for_service(host, service).is_some();
        let account = Some(resolved_account.as_str()).filter(|a| !a.is_empty());
        let Some(secret) = read_secret(host, service, account) else {
            return if exists {
                KeychainRead::Unreadable
            } else {
                KeychainRead::Absent
            };
        };
        KeychainRead::Read(KeychainItem {
            service: service.to_string(),
            account: resolved_account,
            secret,
            trust_app: None,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (host, service, account);
        KeychainRead::Absent
    }
}

/// The exact bytes of a generic-password secret, or `None` when the item is
/// absent, empty or not handed over.
///
/// Reading another app's secret raises a Keychain authorization dialog (this
/// tool isn't in the item's ACL until the user clicks "Always Allow" once), so
/// every read is bounded by [`KEYCHAIN_PROMPT_BUDGET`]: an ignored prompt must
/// not hang the export, which still transfers the session without the key.
pub(crate) fn read_secret(
    host: &dyn HostEffects,
    service: &str,
    account: Option<&str>,
) -> Option<Vec<u8>> {
    let find = |print: &str| {
        let mut args = vec!["find-generic-password", "-s", service, print];
        args.extend(account.into_iter().flat_map(|a| ["-a", a]));
        host.run(
            &HostCommand::new(EffectKind::KeychainRead, "security")
                .args(args)
                .timeout(KEYCHAIN_PROMPT_BUDGET),
        )
        .ok()
        .filter(|output| output.success)
    };
    let mut secret = find("-w")?.stdout;
    if secret.last() == Some(&b'\n') {
        secret.pop();
    }
    // `-w` prints a secret holding anything but printable ASCII (a line break,
    // an accent) as bare hex, which a secret that is itself hex looks just
    // like. `-g` tells them apart, on stderr: `password: 0x<hex>  "..."` for
    // the first, `password: "..."` for the second.
    let printed_as_hex =
        hex::decode(&secret).is_ok_and(|bytes| bytes.iter().any(|b| !(b' '..=b'~').contains(b)));
    if printed_as_hex {
        let shown = find("-g")?.stderr;
        let shown = String::from_utf8_lossy(&shown);
        let shown = shown.lines().find_map(|l| l.strip_prefix("password: "))?;
        if let Some(bytes) = printed_hex(shown) {
            secret = bytes?;
        }
    }
    (!secret.is_empty()).then_some(secret)
}

/// The bytes of what `security` prints as `0x<hex>  "<escaped>"`: `None` when
/// `printed` is not that, `Some(None)` when its hex is malformed.
fn printed_hex(printed: &str) -> Option<Option<Vec<u8>>> {
    let digits = printed.strip_prefix("0x")?.split_whitespace().next();
    Some(hex::decode(digits.unwrap_or_default()).ok())
}

/// How long to wait for a Keychain authorization dialog before giving up and
/// transferring the session without the key.
const KEYCHAIN_PROMPT_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

/// Parse the account (`acct`) of the first generic-password item matching
/// `service` from its attribute dump. macOS only.
#[cfg(target_os = "macos")]
fn account_for_service(host: &dyn HostEffects, service: &str) -> Option<String> {
    let output = host
        .run(
            &HostCommand::new(EffectKind::KeychainRead, "security")
                .args(["find-generic-password", "-s", service])
                .timeout(KEYCHAIN_PROMPT_BUDGET),
        )
        .ok()?;
    if !output.success {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // Lines look like:  "acct"<blob>="Slack Key"
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("\"acct\"<blob>=") {
            return printed_text(rest.trim());
        }
    }
    None
}

/// An attribute as `security` prints it: `"text"`, `0x<hex>  "<escaped>"` for
/// one that is not plain ASCII, or `<NULL>` for one never set (empty here).
/// `None` when it is not text.
#[cfg(target_os = "macos")]
fn printed_text(printed: &str) -> Option<String> {
    if printed == "<NULL>" {
        return Some(String::new());
    }
    if let Some(bytes) = printed_hex(printed) {
        return String::from_utf8(bytes?).ok();
    }
    let text = printed.strip_prefix('"').unwrap_or(printed);
    Some(text.strip_suffix('"').unwrap_or(text).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{EffectKind, FakeHost};

    /// A service no host has must read as `Absent`, never `Unreadable` — the
    /// two drive different messages, and crying "approve the prompt" for an app
    /// that was never signed in would send the user chasing a dialog that will
    /// not appear.
    #[test]
    fn a_service_that_does_not_exist_reads_as_absent() {
        let host = FakeHost::new();
        let read = probe_generic(&host, "cua nonexistent service for tests", None);
        assert_eq!(read, KeychainRead::Absent, "got {read:?}");
        assert!(read_generic(&host, "cua nonexistent service for tests", None).is_none());
        // Only reads were attempted, and only against the fake.
        assert!(
            host.calls()
                .iter()
                .all(|call| call.kind == EffectKind::KeychainRead)
        );
    }

    /// On macOS a present, readable item comes back with its account resolved
    /// from the attribute dump — all through the fake host.
    #[cfg(target_os = "macos")]
    #[test]
    fn reads_secret_and_account_through_the_injected_host() {
        use crate::host::HostOutput;
        let host = FakeHost::new().with_responder(|command| {
            Ok(if command.args.iter().any(|a| a == "-w") {
                HostOutput::ok("s3cret\n")
            } else {
                HostOutput::ok("    \"acct\"<blob>=\"Slack Key\"\n")
            })
        });
        let item = read_generic(&host, "Slack Safe Storage", None).expect("read");
        assert_eq!(item.account, "Slack Key");
        assert_eq!(item.secret, b"s3cret");
        assert!(host.calls().iter().all(|c| c.program == "security"));
    }

    /// `security` prints an account that is not plain ASCII as hex, and one
    /// that was never set as `<NULL>`. Neither is the account's name.
    #[cfg(target_os = "macos")]
    #[test]
    fn accounts_that_security_does_not_print_as_text_are_understood() {
        use crate::host::HostOutput;
        for (printed, account) in [
            (r#"0x4A6F73C3A9  "Jos\303\251""#, "Jos\u{e9}"),
            ("<NULL>", ""),
            (r#""a "quoted" name""#, r#"a "quoted" name"#),
            (r#""0x41""#, "0x41"),
        ] {
            let host = FakeHost::new().with_responder(move |command| {
                let asked = command.args.iter().position(|a| a == "-a");
                Ok(if !command.args.iter().any(|a| a == "-w") {
                    HostOutput::ok(format!("    \"acct\"<blob>={printed}\n"))
                } else if asked.is_none_or(|at| command.args[at + 1] == account) {
                    HostOutput::ok("s3cret\n")
                } else {
                    HostOutput::failed()
                })
            });
            match probe_generic(&host, "Some App", None) {
                KeychainRead::Read(item) => {
                    assert_eq!(item.account, account);
                    assert_eq!(item.secret, b"s3cret");
                }
                other => panic!("{printed}: {other:?}"),
            }
        }
    }

    /// What `security` prints for each secret, as macOS 27 does.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_secret_is_the_bytes_it_was_however_security_prints_it() {
        use crate::host::HostOutput;
        for (w, g, secret) in [
            (
                "7b0a20202261223a20310a7d",
                "password: 0x7B0A20202261223A20310A7D  \"{\\012  \"a\": 1\\012}\"\n",
                Some("{\n  \"a\": 1\n}"),
            ),
            (
                "4a6f73c3a9",
                "password: 0x4A6F73C3A9  \"Jos\\303\\251\"\n",
                Some("Jos\u{e9}"),
            ),
            // Secrets that are hex themselves.
            ("c3a9", "password: \"c3a9\"\n", Some("c3a9")),
            ("73656372", "", Some("73656372")),
            // The second read was refused: no secret, never the wrong one.
            ("4a6f73c3a9", "", None),
        ] {
            let host = FakeHost::new().with_responder(move |command| {
                let asked = |flag: &str| command.args.iter().any(|a| a == flag);
                Ok(if asked("-w") {
                    HostOutput::ok(format!("{w}\n"))
                } else if asked("-g") && g.is_empty() {
                    HostOutput::failed()
                } else {
                    HostOutput {
                        success: true,
                        stdout: b"    \"acct\"<blob>=\"me\"\n".to_vec(),
                        stderr: if asked("-g") { g.into() } else { Vec::new() },
                    }
                })
            });
            let read = match probe_generic(&host, "Some App", None) {
                KeychainRead::Read(item) => Some(item.secret),
                other => {
                    assert_eq!(other, KeychainRead::Unreadable, "{w}");
                    None
                }
            };
            assert_eq!(read.as_deref(), secret.map(str::as_bytes), "{w}");
            assert!(host.calls().iter().all(|c| c.timeout.is_some()));
        }
    }

    /// A locked keychain asks for its password on any lookup: none may wait
    /// for an answer for ever.
    #[cfg(target_os = "macos")]
    #[test]
    fn every_keychain_lookup_has_a_deadline() {
        let host = FakeHost::new();
        probe_generic(&host, "Some Safe Storage", None);
        let calls = host.calls_of(EffectKind::KeychainRead);
        assert!(!calls.is_empty());
        for call in calls {
            assert!(call.timeout.is_some(), "{call:?}");
        }
    }
}
