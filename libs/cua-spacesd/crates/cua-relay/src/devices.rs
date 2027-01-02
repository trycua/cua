// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Client-device enrollment of the account mode.
//!
//! A device that acts as a client of an account (lists its machines,
//! connects to them) holds a P-256 key pair (the OS keychain on macOS and
//! Windows, a 0600 file elsewhere) and is enrolled one of two ways:
//!
//! - a fresh interactive sign-in: the account token's `auth_time` is no
//!   older than the bootstrap window ([`DevicePolicy::bootstrap_max_auth_age_secs`],
//!   10 minutes by default), plus proof of the device key. By default this
//!   enrolls *any* device of the account at once -- its first, a re-key of a
//!   machine it already has, or a brand-new one -- the way signing in adds a
//!   device to a tailnet. A brand-new device enrolled so is audited as
//!   `device_enrolled` by [`BY_FRESH_SIGN_IN`] with a detail naming it a
//!   new device of the account;
//! - approval from an already enrolled device of the same account, by the
//!   one-time code the new device shows or by picking it from the pending
//!   list. A device on a long-lived (refreshed) session -- no fresh
//!   `auth_time` -- always needs this.
//!
//! Why a fresh sign-in alone is enough by default: whoever can complete an
//! interactive sign-in to the account already *is* the account to the
//! identity provider; requiring a second device to approve the first does
//! not stop an account takeover, it only makes the owner's own second Mac
//! wait for a code (and an identity provider that does not mark a social
//! login's email verified, or report `amr`, made that the common case).
//! Account compromise is sign-in compromise, and the defences belong
//! there (the IdP's MFA and session policy). The relay narrows what a
//! stolen credential can do: a refreshed or long-lived token cannot enroll
//! (fresh `auth_time` only), a stolen token without the device key cannot
//! open a session (key proof per session), every enrollment is audited
//! with how it happened, any enrolled device can revoke another (ending its
//! sessions at once), and a relay may switch to the stricter policy.
//!
//! The strict policy ([`DevicePolicy::require_approval`],
//! `--device-require-approval` / `CUA_RELAY_DEVICE_REQUIRE_APPROVAL`, off by
//! default; `phones` limits it to phone-class devices, see
//! [`DevicePolicy::approval_phones_only`]) restores approval for brand-new devices: a fresh sign-in then
//! enrolls only an account's first device (or its only one, after it
//! expired; while no device enrolled through a real second factor exists),
//! a re-key of a machine that already has a live device on the account
//! (same machine id, a new key), and, for a verified email, a token whose
//! authentication context proves a second factor (`acr`/`amr`; see
//! [`crate::oidc::Identity::mfa`]). Any other new device waits for an
//! approval.
//!
//! During the migration grace period (ended by default; see
//! [`DevicePolicy::grace_secs`]) an account with no enrolled device may also
//! bootstrap without a fresh sign-in (audited).
//!
//! A device may report a machine id (a hash of the host's hardware or
//! install identity, keyed per account here). When a new key of the same
//! machine enrolls (another build of the app keeps its own key, the key was
//! lost), it replaces the machine's older records: they are revoked as
//! superseded, their sessions end, and listings show the machine once. The
//! machine id is a claim, never a factor for *whom* it replaces; under the
//! strict policy it is, however, one of the ways a fresh sign-in alone is
//! allowed to enroll without an approval (a re-key of a machine the account
//! already trusts).
//!
//! Enrollment lasts `device_ttl` (30 days by default) and slides while the
//! device is in use: each session it opens (a proof of its key) moves the
//! end to `device_ttl` from then, persisted when that moves it by more than
//! [`RENEW_STEP_SECS`]. A device unused for `device_ttl` expires and needs
//! one approval or a fresh sign-in again; a session never revives an
//! expired device. Per session the device proves its key
//! (`POST /v1/devices/session`, a signed timestamp) and gets a short-lived
//! opaque session token it sends as `x-cua-device-session` with its account
//! token. Hosts are never involved: a hosted-only machine registers with its
//! machine token and is never enrolled as a client.
//!
//! Every enrollment change, device session and machine access is recorded
//! in the account's audit log (bounded per account and for the whole relay,
//! appended to its own file next to the devices file; see [`AuditLog`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::archive_erasure::ArchiveErasures;
use crate::assertion::{now_secs, remove_stale_temps, write_private};
use crate::journal;
use crate::persist::{Durable, MapUndo, StateFile};
use crate::storage::{store, Storage};

/// Header carrying the device session token.
pub const DEVICE_SESSION_HEADER: &str = "x-cua-device-session";
/// Response header set while an unenrolled device is let through during the
/// migration grace period: `required; enforce-after=<unix seconds>`.
pub const ENROLLMENT_HEADER: &str = "x-cua-device-enrollment";
/// Device id prefix.
pub const DEVICE_ID_PREFIX: &str = "dev_";
/// Audit events kept per account (S9; raised from an earlier 500 so a
/// chattier account does not push older, still-relevant events out of
/// range as quickly; export the full chain with `GET /v1/audit?format=jsonl`
/// before it does either way).
///
/// Many accounts share [`AUDIT_TOTAL_ENTRIES`] and [`AUDIT_TOTAL_BYTES`],
/// whichever is reached first, so an account may keep fewer.
pub const AUDIT_LIMIT: usize = 5_000;
/// Audit entries kept in memory for all accounts together. Past it the
/// oldest go first, whosever they are.
pub const AUDIT_TOTAL_ENTRIES: usize = 50_000;
/// Bytes of audit entries (as JSON lines) kept in memory for all accounts
/// together.
pub const AUDIT_TOTAL_BYTES: u64 = 24 << 20;
/// Size at which the audit log file rotates. The active file and the one
/// before it are all there is on disk, so at most twice this. Larger than
/// [`AUDIT_TOTAL_BYTES`], so one file alone holds what memory keeps.
pub const AUDIT_SEGMENT_BYTES: u64 = 32 << 20;
/// Longest text recorded in one field of an audit event; the rest is cut.
const AUDIT_FIELD_BYTES: usize = 1_024;
/// How long a one-time enrollment code is valid.
pub const CODE_TTL_SECS: u64 = 600;
/// Accepted clock skew of signed timestamps.
pub const PROOF_SKEW_SECS: u64 = 120;
/// Minimum time between two recorded accesses of one machine by one
/// device (or user).
pub const ACCESS_AUDIT_INTERVAL_SECS: u64 = 600;
/// Devices one account may register.
pub const MAX_DEVICES_PER_ACCOUNT: usize = 64;
/// Live device sessions one account may have. A new one past it ends the
/// account's session closest to its end; that client opens another.
pub const MAX_SESSIONS_PER_ACCOUNT: usize = 4_096;
/// Live device sessions of all accounts together (same rule).
pub const MAX_SESSIONS: usize = 100_000;
/// Bytes of live device sessions (as journal lines) of all accounts.
const MAX_SESSION_BYTES: u64 = 24 << 20;
/// Most of the session journal (and of an earlier relay's session map) that
/// is read at start.
const SESSIONS_READ_BYTES: u64 = 64 << 20;
/// Recorded accesses remembered to leave out repeats
/// ([`DeviceStore::audit_throttled`]).
const MAX_THROTTLED: usize = 50_000;
/// Used device proofs remembered for one account (each for about four
/// minutes). Past it that account's new ones are refused.
const MAX_PROOFS_PER_ACCOUNT: usize = 2_048;
/// Used device proofs of all accounts past which each account gets an equal
/// share of this, so that no account can take the room of another.
const MAX_PROOFS: usize = 100_000;

/// Devices of one account waiting for an approval (a live one-time code)
/// at once.
pub const MAX_WAITING_PER_ACCOUNT: usize = 5;
/// `enrolled_by` of a device enrolled by a fresh interactive sign-in.
pub const BY_FRESH_SIGN_IN: &str = "bootstrap:fresh-sign-in";
/// Minimum move of `enrolled_until` that a session's sliding renewal
/// records (at most half the TTL), so an active device is not rewritten
/// for every session.
pub const RENEW_STEP_SECS: u64 = 86_400;
/// Why a phone may not enroll a computer.
const PHONE_APPROVES_COMPUTER: &str =
    "a phone cannot approve a computer; approve it from a computer";
/// `enrolled_by` of a device enrolled during the migration grace period.
pub const BY_GRACE: &str = "bootstrap:grace";

/// Domain-separated message a device signs to register itself. (The
/// account is not part of it: a device key belongs to one account, which
/// the store enforces.)
pub fn register_message(device: &str, ts: u64) -> String {
    format!("cua-device-register/v1\n{device}\n{ts}")
}

/// Domain-separated message a device signs to open a session.
pub fn session_message(device: &str, ts: u64) -> String {
    format!("cua-device-session/v1\n{device}\n{ts}")
}

/// The device id of an uncompressed P-256 public key.
pub fn device_id(public_key: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key);
    format!("{DEVICE_ID_PREFIX}{}", &hex::encode(digest.as_ref())[..24])
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// Decodes a base64url uncompressed P-256 public key (65 bytes).
pub fn decode_public_key(key: &str) -> Result<Vec<u8>, String> {
    let raw = b64()
        .decode(key.trim())
        .map_err(|_| "public_key is not base64url".to_owned())?;
    if raw.len() != 65 || raw[0] != 4 {
        return Err("public_key must be an uncompressed P-256 point".into());
    }
    Ok(raw)
}

/// Verifies a base64url fixed-size (r‖s) ECDSA P-256 SHA-256 signature.
pub fn verify(public_key: &[u8], message: &str, signature: &str) -> bool {
    let Ok(sig) = b64().decode(signature.trim()) else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, public_key)
        .verify(message.as_bytes(), &sig)
        .is_ok()
}

fn sha256_hex(text: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref())
}

/// The stored form of a device's reported machine id: keyed by the account,
/// so one machine used with two accounts cannot be linked across them.
/// `None` for an empty or oversized id.
fn machine_key(account: &str, machine_id: &str) -> Option<String> {
    let id = machine_id.trim();
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return None;
    }
    Some(sha256_hex(&format!(
        "cua-device-machine/v1\n{account}\n{id}"
    )))
}

/// Where a device stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    /// Registered, waiting for an approval.
    Pending,
    /// Enrolled and within its TTL.
    Enrolled,
    /// Enrolled once; re-verification is due.
    Expired,
    /// Revoked (terminal).
    Revoked,
}

/// A client device of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// `dev_…`, derived from the public key.
    pub id: String,
    /// Owning account.
    pub account: String,
    /// User who registered it.
    pub user: String,
    /// Display name.
    pub name: String,
    /// Uncompressed P-256 public key, base64url.
    pub public_key: String,
    /// Registration time.
    pub created_at: u64,
    /// Last enrollment (approval or bootstrap).
    #[serde(default)]
    pub enrolled_at: Option<u64>,
    /// End of the current enrollment.
    #[serde(default)]
    pub enrolled_until: Option<u64>,
    /// Approving device id, or [`BY_FRESH_SIGN_IN`] / [`BY_GRACE`].
    #[serde(default)]
    pub enrolled_by: Option<String>,
    /// Revocation time.
    #[serde(default)]
    pub revoked_at: Option<u64>,
    /// The device of the same machine that replaced this one (a re-key);
    /// set with `revoked_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// The machine the device runs on ([`machine_key`] of the id it
    /// reported), when it reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Enrolled through a real second factor: a fresh sign-in, or an
    /// approval from a device that was. Devices bootstrapped during the
    /// grace period (and those they approve) are not.
    #[serde(default)]
    pub strong: bool,
    /// Last session opened.
    #[serde(default)]
    pub last_seen: Option<u64>,
    /// Operating system the device reported (`macos`, `windows`, `linux`).
    #[serde(default)]
    pub platform: String,
    /// A phone (the Cua Spaces phone app): a smaller kind of device that
    /// reaches machines through a short list of calls only
    /// ([`crate::phone`]). Sticky: once a device is a phone it stays one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub phone: bool,
    /// What the device says it can host for the pool, fixed once it is
    /// enrolled like its name and platform. A phone states none today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<crate::phone::Capabilities>,
    /// SHA-256 of the pending one-time code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_sha256: Option<String>,
    /// When the pending code expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_expires: Option<u64>,
}

impl DeviceRecord {
    /// Whether this is a phone: marked as one, or enrolled as an iPhone, iPad or
    /// Android before the mark existed (the mark is also backfilled when the
    /// store is opened).
    pub fn is_phone(&self) -> bool {
        self.phone || crate::phone::platform_is_phone(&self.platform)
    }

    /// The state at `now`.
    pub fn state(&self, now: u64) -> DeviceState {
        if self.revoked_at.is_some() {
            return DeviceState::Revoked;
        }
        match self.enrolled_until {
            Some(until) if until > now => DeviceState::Enrolled,
            Some(_) => DeviceState::Expired,
            None => DeviceState::Pending,
        }
    }
}

/// What the store keeps about a device's pairing request besides the
/// one-time code in its [`DeviceRecord`]: dropped once the device is
/// enrolled or revoked, or the code expires ([`State::prune_requests`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PairingRequest {
    /// The address the device asked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_ip: Option<String>,
    /// Someone said no. Kept (without the address) until the device
    /// registers again, so it is told so and cannot be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    denied_at: Option<u64>,
}

/// A device waiting for a decision, found by its one-time code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingRequest {
    /// The device.
    pub device: DeviceRecord,
    /// When it asked (Unix seconds).
    pub requested_at: u64,
    /// When its code stops working (Unix seconds).
    pub expires_at: u64,
    /// The address it asked from, when known.
    pub requested_ip: Option<String>,
}

/// The answer to a pairing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Enroll the device.
    Approve,
    /// Refuse it.
    Deny,
}

/// The key of a device as a person compares it on two screens: the first 16
/// hex digits of the SHA-256 of its public key (those of its id), in groups
/// of four.
pub fn fingerprint(public_key: &str) -> Option<String> {
    let raw = decode_public_key(public_key).ok()?;
    let digest = hex::encode_upper(ring::digest::digest(&ring::digest::SHA256, &raw).as_ref());
    Some([&digest[..4], &digest[4..8], &digest[8..12], &digest[12..16]].join(" "))
}

/// One audit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    /// Unix seconds.
    pub ts: u64,
    /// `device_registered`, `device_enrolled`, `device_approved`,
    /// `device_denied`, `device_rekeyed`,
    /// `device_renamed`, `device_revoked`, `device_session`, `machine_access`,
    /// `shared_access`, `unenrolled_access`, `share_added`,
    /// `share_removed`, `machine_registered`, `machine_removed`,
    /// `sharing_stopped`, `sharing_started`, `share_left` (someone left a
    /// machine shared with them; owner log), `machine_left` (their own log).
    pub kind: String,
    /// Acting device, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Machine concerned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Other party (user id or email, approving device, allowlist entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Free-form detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AuditEvent {
    /// An event of `kind` now.
    pub fn new(kind: &str) -> Self {
        Self::at(kind, now_secs())
    }

    /// Cuts overlong fields: an entry's size is bounded whatever a caller
    /// puts in one.
    fn clipped(mut self) -> Self {
        journal::clip(&mut self.kind, AUDIT_FIELD_BYTES);
        for text in [
            &mut self.device,
            &mut self.machine,
            &mut self.subject,
            &mut self.detail,
        ]
        .into_iter()
        .flatten()
        {
            journal::clip(text, AUDIT_FIELD_BYTES);
        }
        self
    }

    fn at(kind: &str, ts: u64) -> Self {
        Self {
            ts,
            kind: kind.into(),
            device: None,
            machine: None,
            subject: None,
            detail: None,
        }
    }

    /// With the acting device.
    pub fn device(mut self, device: Option<&str>) -> Self {
        self.device = device.map(str::to_owned);
        self
    }

    /// With the machine.
    pub fn machine(mut self, machine: &str) -> Self {
        self.machine = Some(machine.to_owned());
        self
    }

    /// With the other party.
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// With a detail.
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// The "previous hash" of an account's first audit entry ever.
pub const AUDIT_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// One audit log entry, hash-chained (S9), like the Keyvault's own
/// (`cua_keyvault::audit`): `hash` covers `prev`, `seq` and this entry's
/// event; `mac` is an HMAC-SHA256 of `hash` under a key only the running
/// relay holds (generated on first use, next to the devices file, 0600;
/// never derivable from the devices/audit log files alone). Editing,
/// reordering or deleting an entry breaks the hash chain from that point
/// on for anyone re-deriving it from the log file; producing a `mac` that
/// still verifies needs the relay's own audit key, so a copy of the log
/// file alone (a backup, a disk snapshot) cannot be edited undetectably.
/// Retention still trims the oldest entries ([`AUDIT_LIMIT`] per account,
/// [`AUDIT_TOTAL_ENTRIES`] and [`AUDIT_TOTAL_BYTES`] overall): the oldest *retained* entry's own `hash`/`mac` are
/// still checked by [`DeviceStore::verify_audit_chain`], but nothing before
/// it is, since it is gone.
///
/// `#[serde(default)]` on the chain fields lets this also deserialize a
/// pre-S9 devices file, whose audit entries are plain [`AuditEvent`]s with
/// none of them: those come back with `seq == 0`, a sentinel
/// [`chain_append`] never produces (it starts at 1), which
/// [`DeviceStore::open`] uses to detect and migrate them (rebuild the chain
/// from the existing events) instead of refusing to start on an upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// 1-based, per account, never reused (kept across trims). `0` for an
    /// entry read from a pre-S9 file, before [`DeviceStore::open`] migrates
    /// it.
    #[serde(default)]
    pub seq: u64,
    /// The event.
    #[serde(flatten)]
    pub event: AuditEvent,
    /// The previous *retained* entry's `hash`, or [`AUDIT_GENESIS`].
    /// Empty for an unmigrated pre-S9 entry.
    #[serde(default)]
    pub prev: String,
    /// SHA-256 of `prev`, `seq` and the event's canonical JSON, hex.
    /// Empty for an unmigrated pre-S9 entry.
    #[serde(default)]
    pub hash: String,
    /// HMAC-SHA256 of `hash` under the relay's audit key, hex. Empty for an
    /// unmigrated pre-S9 entry.
    #[serde(default)]
    pub mac: String,
    /// When it was recorded, in microseconds, later than every entry of any
    /// account before it: the order in which the oldest go once all accounts
    /// reach their limit. Not part of the chain. 0 for an entry of an
    /// earlier relay.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub at_us: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl std::ops::Deref for AuditEntry {
    type Target = AuditEvent;
    fn deref(&self) -> &AuditEvent {
        &self.event
    }
}

fn chain_hash(prev: &str, seq: u64, event: &AuditEvent) -> String {
    let body = serde_json::to_vec(event).expect("audit event serializes");
    let mut input = Vec::with_capacity(prev.len() + 8 + body.len());
    input.extend_from_slice(prev.as_bytes());
    input.extend_from_slice(&seq.to_be_bytes());
    input.extend_from_slice(&body);
    hex::encode(ring::digest::digest(&ring::digest::SHA256, &input).as_ref())
}

fn chain_mac(key: &[u8; 32], hash: &str) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    hex::encode(ring::hmac::sign(&key, hash.as_bytes()).as_ref())
}

/// The entry that appends `event` to `log`, hash-chained from its tail.
fn chain_next(log: &[AuditEntry], event: AuditEvent, audit_key: &[u8; 32]) -> AuditEntry {
    let prev = log
        .last()
        .map(|e| e.hash.clone())
        .unwrap_or_else(|| AUDIT_GENESIS.to_owned());
    let seq = log.last().map(|e| e.seq).unwrap_or(0) + 1;
    let hash = chain_hash(&prev, seq, &event);
    let mac = chain_mac(audit_key, &hash);
    AuditEntry {
        seq,
        event,
        prev,
        hash,
        mac,
        at_us: 0,
    }
}

/// Appends `event` to `log`, hash-chained from its current tail.
fn chain_append(log: &mut Vec<AuditEntry>, event: AuditEvent, audit_key: &[u8; 32]) {
    let entry = chain_next(log, event, audit_key);
    log.push(entry);
}

/// `text` with `account` and each of `emails` (any case) replaced.
pub(crate) fn scrub(text: &str, account: &str, emails: &[String], with: &str) -> String {
    let mut out = text.replace(account, with);
    for e in emails.iter().filter(|e| !e.is_empty()) {
        // ASCII lowering keeps byte offsets.
        while let Some(at) = out.to_ascii_lowercase().find(&e.to_ascii_lowercase()) {
            out.replace_range(at..at + e.len(), with);
        }
    }
    out
}

/// What an erased account is called in other accounts' logs.
const ERASED_NAME: &str = "deleted account";

/// Replaces `account` and `emails` in `event`'s fields by `with`. Returns
/// whether it named them.
fn scrub_event(event: &mut AuditEvent, account: &str, emails: &[String], with: &str) -> bool {
    let mut changed = false;
    for text in [
        &mut event.device,
        &mut event.machine,
        &mut event.subject,
        &mut event.detail,
    ]
    .into_iter()
    .flatten()
    {
        let new = scrub(text, account, emails, with);
        changed |= new != *text;
        *text = new;
    }
    changed
}

/// Replaces `account` and `emails` in the entries of `log` that name them
/// with "deleted account", then re-chains the log from the first changed
/// entry (same `seq`, new `prev`, `hash` and `mac` under `audit_key`), so it
/// still verifies. Returns how many entries changed; a log that names
/// neither is left byte for byte as it was.
fn rewrite_audit(
    log: &mut [AuditEntry],
    account: &str,
    emails: &[String],
    audit_key: &[u8; 32],
) -> usize {
    let mut first = None;
    let mut changed = 0;
    for (i, e) in log.iter_mut().enumerate() {
        if scrub_event(&mut e.event, account, emails, ERASED_NAME) {
            changed += 1;
            first.get_or_insert(i);
        }
    }
    let Some(first) = first else {
        return 0;
    };
    for i in first..log.len() {
        if i > 0 {
            log[i].prev = log[i - 1].hash.clone();
        }
        log[i].hash = chain_hash(&log[i].prev, log[i].seq, &log[i].event);
        log[i].mac = chain_mac(audit_key, &log[i].hash);
    }
    changed
}

/// Why chain verification failed: the entry's sequence number and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainBroken {
    /// The first entry found broken.
    pub seq: u64,
    /// `"mac"` (the entry was edited, or produced with a different audit
    /// key) or `"prev"` (an entry is missing, reordered, or its neighbor
    /// was edited).
    pub reason: &'static str,
}

/// Verifies `log`'s hash chain is internally consistent under `audit_key`:
/// every entry's `mac` matches its `hash`, and every entry after the first
/// chains from its predecessor's `hash`. The first retained entry's own
/// `prev` is not checked against anything earlier (it may be
/// [`AUDIT_GENESIS`], or the hash of an entry retention already dropped).
pub fn verify_audit_chain(log: &[AuditEntry], audit_key: &[u8; 32]) -> Result<(), ChainBroken> {
    let mut prev_hash: Option<&str> = None;
    for entry in log {
        if chain_hash(&entry.prev, entry.seq, &entry.event) != entry.hash
            || chain_mac(audit_key, &entry.hash) != entry.mac
        {
            return Err(ChainBroken {
                seq: entry.seq,
                reason: "mac",
            });
        }
        if let Some(prev) = prev_hash {
            if entry.prev != prev {
                return Err(ChainBroken {
                    seq: entry.seq,
                    reason: "prev",
                });
            }
        }
        prev_hash = Some(&entry.hash);
    }
    Ok(())
}

/// Rebuilds the hash chain (S9) for every account whose persisted log
/// predates it. A pre-S9 devices file's audit entries are plain
/// [`AuditEvent`]s with no `seq`/`prev`/`hash`/`mac`; [`AuditEntry`]'s
/// `#[serde(default)]` on those fields lets them deserialize at all, but
/// leaves every one with the sentinel `seq == 0` ([`chain_append`] starts
/// at 1 and never produces it). An account whose log has one is migrated in
/// place: its events, in their existing order, are re-appended through
/// [`chain_append`] so the log becomes a genuine chain under `audit_key`.
/// Mixing migrated and already-chained entries in one log never happens in
/// practice (a file is either pre-S9 throughout or not), so finding the
/// sentinel anywhere in an account's log is enough to rebuild that whole
/// log rather than require it to already be entry-by-entry consistent.
/// Returns whether anything was migrated (the caller persists the result).
fn migrate_legacy_audit(
    audit: &mut BTreeMap<String, Vec<AuditEntry>>,
    audit_key: &[u8; 32],
) -> bool {
    let mut migrated = false;
    for log in audit.values_mut() {
        if log.iter().any(|entry| entry.seq == 0) {
            let events: Vec<AuditEvent> =
                std::mem::take(log).into_iter().map(|e| e.event).collect();
            for event in events {
                chain_append(log, event, audit_key);
            }
            migrated = true;
        }
    }
    migrated
}

/// The devices file: devices only. Audit entries live in [`AuditLog`]'s
/// own file, so an audit event never rewrites this one.
#[derive(Debug, Default, Clone, Serialize)]
struct State {
    /// Start of the migration grace period (first start with devices).
    grace_started_at: u64,
    devices: BTreeMap<String, DeviceRecord>,
    /// Pairing requests by device id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    requests: BTreeMap<String, PairingRequest>,
    /// Audit events of the change being applied, appended to the audit log
    /// once the change is persisted ([`DeviceStore::mutate`]).
    #[serde(skip)]
    pending_audit: Vec<(String, AuditEvent)>,
}

impl State {
    /// Forgets the requests that are over: the device is gone, enrolled or
    /// revoked, or its code expired. A denial stays.
    fn prune_requests(&mut self, now: u64) {
        let devices = &self.devices;
        self.requests.retain(|id, r| {
            devices.get(id).is_some_and(|d| {
                matches!(d.state(now), DeviceState::Pending | DeviceState::Expired)
                    && (r.denied_at.is_some() || d.code_expires.is_some_and(|e| e > now))
            })
        });
    }

    fn denied(&self, device: &str) -> bool {
        self.requests
            .get(device)
            .is_some_and(|r| r.denied_at.is_some())
    }

    /// `account`'s device waiting for a decision that shows `code`. Compares
    /// every code of the account in constant time; other accounts' codes are
    /// never looked at.
    fn waiting(&self, account: &str, code: &str, now: u64) -> Result<&DeviceRecord, DeviceError> {
        use subtle::ConstantTimeEq as _;
        let hash = sha256_hex(&normalize_code(code));
        let mut found = None;
        for d in self.devices.values().filter(|d| d.account == account) {
            let Some(want) = &d.code_sha256 else { continue };
            if bool::from(want.as_bytes().ct_eq(hash.as_bytes())) {
                found = Some(d);
            }
        }
        let device = found
            .filter(|d| {
                // An expired enrollment asks again the same way a new device does.
                matches!(d.state(now), DeviceState::Pending | DeviceState::Expired)
                    && !self.denied(&d.id)
            })
            .ok_or(DeviceError::RequestNotFound)?;
        if device.code_expires.is_none_or(|e| e <= now) {
            return Err(DeviceError::CodeExpired);
        }
        Ok(device)
    }
}

/// The devices file as read: earlier relays also kept every account's
/// audit log in it, which [`DeviceStore::open`] moves to the audit log file.
#[derive(Debug, Default, Deserialize)]
struct StoredState {
    #[serde(default)]
    grace_started_at: u64,
    #[serde(default)]
    devices: BTreeMap<String, DeviceRecord>,
    #[serde(default)]
    requests: BTreeMap<String, PairingRequest>,
    #[serde(default)]
    audit: LegacyAudit,
}

/// The audit logs inside an earlier relay's devices file, read entry by
/// entry into a bounded [`AuditLog`].
#[derive(Debug, Default)]
struct LegacyAudit(Option<AuditLog>);

impl<'de> Deserialize<'de> for LegacyAudit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

        struct Accounts;
        impl<'de> Visitor<'de> for Accounts {
            type Value = AuditLog;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of audit logs")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<AuditLog, A::Error> {
                let mut audit = AuditLog::in_memory();
                while let Some(account) = map.next_key::<String>()? {
                    map.next_value_seed(Entries {
                        account: &account,
                        audit: &mut audit,
                    })?;
                }
                Ok(audit)
            }
        }

        struct Entries<'a> {
            account: &'a str,
            audit: &'a mut AuditLog,
        }
        impl<'de> DeserializeSeed<'de> for Entries<'_> {
            type Value = ();
            fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
                deserializer.deserialize_seq(self)
            }
        }
        impl<'de> Visitor<'de> for Entries<'_> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of audit entries")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while let Some(entry) = seq.next_element::<AuditEntry>()? {
                    self.audit.insert(self.account, entry);
                }
                Ok(())
            }
        }

        let audit = deserializer.deserialize_map(Accounts)?;
        Ok(Self((audit.entries > 0).then_some(audit)))
    }
}

/// The live device sessions are kept in the devices file's path plus this
/// suffix, so a relay restart does not cut every client off until its
/// session expires: an append-only journal, one line per session opened
/// (`{"open": <token hash>, ...}`) or ended (`{"end": <token hash>}`).
pub const SESSIONS_FILE_SUFFIX: &str = ".sessions.jsonl";

/// Where earlier relays kept the sessions, as one JSON map rewritten on
/// every change; read once and replaced by the journal.
const LEGACY_SESSIONS_FILE_SUFFIX: &str = ".sessions.json";

/// Lines the session journal may hold beyond twice the live sessions
/// before it is rewritten with only the live ones.
const SESSIONS_COMPACT_SLACK: usize = 4_096;

/// The audit log file is the devices file's path plus this suffix.
pub const AUDIT_FILE_SUFFIX: &str = ".audit.jsonl";

/// One line of the audit log file.
#[derive(Serialize)]
struct AuditLineOut<'a> {
    account: &'a str,
    #[serde(flatten)]
    entry: &'a AuditEntry,
}

/// One line of the audit log file, read back.
#[derive(Deserialize)]
struct AuditLineIn {
    account: String,
    #[serde(flatten)]
    entry: AuditEntry,
}

/// How much of the audit log is kept, all accounts together.
#[derive(Debug, Clone, Copy)]
struct AuditLimits {
    /// Entries in memory.
    entries: usize,
    /// Bytes of entries in memory, as [`AuditLog::size`] counts them.
    bytes: u64,
    /// Bytes of each of the two files.
    segment: u64,
}

impl Default for AuditLimits {
    fn default() -> Self {
        Self {
            entries: AUDIT_TOTAL_ENTRIES,
            bytes: AUDIT_TOTAL_BYTES,
            segment: AUDIT_SEGMENT_BYTES,
        }
    }
}

/// Every account's audit log: in memory the last [`AUDIT_LIMIT`] entries per
/// account, within [`AuditLimits`] for all of them together, and, for a
/// persisted store, an append-only journal of one JSON line per entry
/// (`{"account": ..., <entry>}`).
///
/// Recording an event appends one line. The journal rotates at a fixed size
/// (`crate::journal`): it takes at most two segments on disk, and trimming
/// memory never rewrites it. What memory keeps replaces it only when lines
/// must leave it (an erased account, entries past their age) or after a
/// failed write or an unreadable line; that is bounded by
/// [`AuditLimits::bytes`], not by how much was ever recorded.
#[derive(Debug, Default)]
struct AuditLog {
    /// The active file (written by [`DeviceStore::audit_file`]).
    path: Option<PathBuf>,
    logs: BTreeMap<String, Vec<AuditEntry>>,
    limits: AuditLimits,
    /// Entries in `logs`.
    entries: usize,
    /// Their [`Self::size`].
    bytes: u64,
    /// Time of the oldest entry the files hold once everything queued is
    /// written: memory can have trimmed entries that are still on disk and
    /// expire there. After a failed write the files may hold older ones
    /// ([`StateFile::last_ok`] tells).
    oldest_on_disk: Option<u64>,
}

impl AuditLog {
    fn path_for(devices_path: &Path) -> PathBuf {
        PathBuf::from(format!("{}{AUDIT_FILE_SUFFIX}", devices_path.display()))
    }

    fn in_memory() -> Self {
        Self::default()
    }

    /// Bytes of `entry`'s line, never less than it really takes: the fixed
    /// parts (names, punctuation and three 20-digit numbers are 185 bytes)
    /// plus its texts.
    fn size(account: &str, entry: &AuditEntry) -> u64 {
        let e = &entry.event;
        let texts = [&e.device, &e.machine, &e.subject, &e.detail]
            .into_iter()
            .flatten()
            .map(|t| journal::json_len(t))
            .sum::<usize>();
        (190 + journal::json_len(account)
            + journal::json_len(&e.kind)
            + texts
            + entry.prev.len()
            + entry.hash.len()
            + entry.mac.len()) as u64
    }

    /// Counts `entries` and `bytes` again after a change to many entries.
    fn recount(&mut self) {
        self.logs.retain(|_, log| !log.is_empty());
        self.entries = self.logs.values().map(Vec::len).sum();
        self.bytes = self
            .logs
            .iter()
            .flat_map(|(account, log)| log.iter().map(move |e| Self::size(account, e)))
            .sum();
    }

    /// Drops every entry recorded before `cutoff` (Unix seconds), oldest
    /// first. Like count trimming this only removes a prefix, so the
    /// retained chain still verifies (its first entry's own `hash`/`mac` are
    /// checked, nothing before it). An account whose whole log expires
    /// starts again at `seq` 1 on its next event. Returns how many entries
    /// were dropped.
    fn trim_before(&mut self, cutoff: u64) -> usize {
        let mut dropped = 0;
        for log in self.logs.values_mut() {
            let n = log.iter().take_while(|e| e.event.ts < cutoff).count();
            log.drain(..n);
            dropped += n;
        }
        if dropped > 0 {
            self.recount();
        }
        dropped
    }

    /// Loads the journal at `path` (empty when missing), reading at most its
    /// two segments, or the end of an oversized file an earlier relay left,
    /// which is moved aside. Memory stays within `limits` throughout.
    fn load(path: PathBuf, limits: AuditLimits) -> std::io::Result<(Self, journal::Loaded)> {
        let mut log = Self {
            limits,
            ..Self::default()
        };
        let loaded = journal::load(&path, limits.segment, limits.bytes, &mut |line: &[u8]| {
            match serde_json::from_slice::<AuditLineIn>(line) {
                Ok(l) => {
                    journal::stamped(l.entry.at_us);
                    log.insert(&l.account, l.entry);
                    true
                }
                Err(_) => false,
            }
        })?;
        if loaded.unreadable > 0 {
            tracing::warn!(
                path = %path.display(),
                dropped = loaded.unreadable,
                "dropped unreadable audit log lines"
            );
        }
        log.path = Some(path);
        Ok((log, loaded))
    }

    /// Adds an already chained entry, trimming the account to
    /// [`AUDIT_LIMIT`] and everything to [`AuditLimits`].
    fn insert(&mut self, account: &str, entry: AuditEntry) {
        self.note_on_disk(entry.event.ts);
        let size = Self::size(account, &entry);
        if !self.logs.contains_key(account) {
            self.logs.insert(account.to_owned(), Vec::new());
        }
        let log = self.logs.get_mut(account).expect("just inserted");
        if entry.seq == 1 && entry.prev == AUDIT_GENESIS && !log.is_empty() {
            // All of the account's entries had left memory, so its chain
            // began anew. Read back from disk, the earlier ones are not
            // part of it.
            let gone: u64 = log.iter().map(|e| Self::size(account, e)).sum();
            self.entries -= log.len();
            self.bytes -= gone;
            log.clear();
        }
        log.push(entry);
        self.entries += 1;
        self.bytes += size;
        if log.len() > AUDIT_LIMIT {
            let excess = log.len() - AUDIT_LIMIT;
            let gone: u64 = log.drain(..excess).map(|e| Self::size(account, &e)).sum();
            self.entries -= excess;
            self.bytes -= gone;
        }
        if self.entries > self.limits.entries || self.bytes > self.limits.bytes {
            self.evict();
        }
    }

    /// Drops the oldest entries of all accounts until a tenth of the limits
    /// is free, so that this pass over every entry is rare.
    fn evict(&mut self) {
        let sizes = self.logs.iter().map(|(account, log)| {
            log.iter().map(move |e| {
                (
                    journal::stamp_or(e.at_us, e.event.ts),
                    Self::size(account, e),
                )
            })
        });
        let drop = journal::excess(
            sizes,
            self.limits.entries - self.limits.entries / 10,
            self.limits.bytes - self.limits.bytes / 10,
        );
        for (log, n) in self.logs.values_mut().zip(drop) {
            log.drain(..n);
        }
        self.recount();
    }

    fn note_on_disk(&mut self, ts: u64) {
        self.oldest_on_disk = Some(self.oldest_on_disk.map_or(ts, |t| t.min(ts)));
    }

    /// Chains `event` onto `account`'s log. Returns the line to append to
    /// the file (`None` in memory); nothing is recorded when it cannot be
    /// encoded.
    fn append(
        &mut self,
        account: &str,
        event: AuditEvent,
        audit_key: &[u8; 32],
    ) -> std::io::Result<Option<Vec<u8>>> {
        let mut entry = chain_next(
            self.logs.get(account).map(Vec::as_slice).unwrap_or(&[]),
            event.clipped(),
            audit_key,
        );
        entry.at_us = journal::stamp();
        let mut line = None;
        if self.path.is_some() {
            let mut l = serde_json::to_vec(&AuditLineOut {
                account,
                entry: &entry,
            })?;
            if l.len() > journal::MAX_LINE_BYTES {
                return Err(std::io::Error::other("audit entry too long"));
            }
            l.push(b'\n');
            line = Some(l);
        }
        self.insert(account, entry);
        Ok(line)
    }

    /// The whole journal as it should be now, for the writer thread (the
    /// retained entries are copied: the lock is not held while it writes).
    fn snapshot(&mut self) -> impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()> + Send {
        let logs = self.logs.clone();
        self.oldest_on_disk = logs.values().flatten().map(|e| e.event.ts).min();
        move |out| {
            for (account, entries) in &logs {
                for entry in entries {
                    serde_json::to_writer(&mut *out, &AuditLineOut { account, entry })?;
                    out.write_all(b"\n")?;
                }
            }
            Ok(())
        }
    }
}

/// Takes one account out of lines of an audit log file that was set aside
/// ([`crate::archive_erasure`]): its own lines are blanked, and other
/// accounts' lines that name it say "deleted account".
pub(crate) struct LineEraser {
    account: String,
    emails: Vec<String>,
    /// How the account's own lines start.
    own: Vec<u8>,
    /// What a line that concerns the account contains, in lower case.
    needles: Vec<Vec<u8>>,
}

impl LineEraser {
    pub(crate) fn new(account: &str, emails: &[String]) -> std::io::Result<Self> {
        let quoted = |s: &str| serde_json::to_string(s).map(String::into_bytes);
        let mut own = b"{\"account\":".to_vec();
        own.extend(quoted(account)?);
        own.push(b',');
        let mut needles = Vec::new();
        for name in std::iter::once(account).chain(emails.iter().map(String::as_str)) {
            let q = quoted(name)?.to_ascii_lowercase();
            if q.len() > 2 {
                needles.push(q[1..q.len() - 1].to_vec());
            }
        }
        Ok(Self {
            account: account.to_owned(),
            emails: emails.to_vec(),
            own,
            needles,
        })
    }

    /// Bytes of the longest text [`Self::names`] looks for.
    pub(crate) fn longest(&self) -> usize {
        self.needles.iter().map(Vec::len).max().unwrap_or(0)
    }

    /// Whether `bytes`, a line or a piece of one, name the account.
    pub(crate) fn names(&self, bytes: &[u8]) -> bool {
        let bytes = bytes.to_ascii_lowercase();
        self.needles
            .iter()
            .any(|n| bytes.windows(n.len()).any(|w| w[0] == n[0] && w == &n[..]))
    }

    /// What to put in `line`'s place, never longer; `None` to leave it.
    pub(crate) fn edit(&self, line: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
        if line.starts_with(&self.own) {
            return Ok(Some(Vec::new()));
        }
        if !self.names(line) {
            return Ok(None);
        }
        let Ok(parsed) = serde_json::from_slice::<AuditLineIn>(line) else {
            // Torn: nothing in it can be used, and it names the account.
            return Ok(Some(Vec::new()));
        };
        if parsed.account == self.account {
            return Ok(Some(Vec::new()));
        }
        // The long form unless it does not fit where the name was.
        for with in [ERASED_NAME, "-"] {
            let mut entry = parsed.entry.clone();
            if !scrub_event(&mut entry.event, &self.account, &self.emails, with) {
                return Ok(None); // Only looked like it (part of a hash).
            }
            let new = serde_json::to_vec(&AuditLineOut {
                account: &parsed.account,
                entry: &entry,
            })?;
            if new.len() <= line.len() {
                return Ok(Some(new));
            }
        }
        Ok(Some(Vec::new()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    account: String,
    device: String,
    expires: u64,
}

/// One line of the session journal.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SessionLine {
    Open {
        open: String,
        #[serde(flatten)]
        session: Session,
    },
    End {
        end: String,
    },
}

/// The live sessions' journal: opening or ending a session appends one
/// line (fsynced); the file is rewritten (streamed, atomic) with only the
/// live sessions once it holds [`SESSIONS_COMPACT_SLACK`] lines more than
/// twice their number, which [`bound_sessions`] limits. Losing it only costs
/// clients a new session, and a session of a device that is no longer
/// enrolled is refused regardless.
#[derive(Debug)]
struct SessionLog {
    path: Option<PathBuf>,
    lines: usize,
    compact_slack: usize,
}

impl Default for SessionLog {
    fn default() -> Self {
        Self {
            path: None,
            lines: 0,
            compact_slack: SESSIONS_COMPACT_SLACK,
        }
    }
}

/// Ends the sessions past the limits, the ones closest to their end first:
/// those of `account` past [`MAX_SESSIONS_PER_ACCOUNT`], and anyone's past
/// `max` sessions or `max_bytes` bytes. Returns the token hashes that went.
fn bound_sessions(
    sessions: &mut HashMap<String, Session>,
    account: Option<&str>,
    max: usize,
    max_bytes: u64,
) -> Vec<String> {
    let mut ended = Vec::new();
    if let Some(account) = account {
        let mut own: Vec<(u64, String)> = sessions
            .iter()
            .filter(|(_, s)| s.account == account)
            .map(|(h, s)| (s.expires, h.clone()))
            .collect();
        if own.len() > MAX_SESSIONS_PER_ACCOUNT {
            own.sort();
            own.truncate(own.len() - MAX_SESSIONS_PER_ACCOUNT);
            ended.extend(own.into_iter().map(|(_, h)| h));
            for h in &ended {
                sessions.remove(h);
            }
        }
    }
    // `{"open":"","account":"","device":"","expires":}` and a number.
    let size = |h: &str, s: &Session| {
        (72 + h.len() + journal::json_len(&s.account) + journal::json_len(&s.device)) as u64
    };
    let mut bytes: u64 = sessions.iter().map(|(h, s)| size(h, s)).sum();
    if sessions.len() > max || bytes > max_bytes {
        let mut all: Vec<(u64, String)> = sessions
            .iter()
            .map(|(h, s)| (s.expires, h.clone()))
            .collect();
        all.sort();
        // A tenth more than needed, so that this is rare.
        let (max, max_bytes) = (max - max / 10, max_bytes - max_bytes / 10);
        for (_, h) in all {
            if sessions.len() <= max && bytes <= max_bytes {
                break;
            }
            if let Some(s) = sessions.remove(&h) {
                bytes -= size(&h, &s);
                ended.push(h);
            }
        }
        tracing::warn!(
            alert = "device_sessions_full",
            ended = ended.len(),
            live = sessions.len(),
            "too many live device sessions: ended the ones closest to their end"
        );
    }
    ended
}

/// The session journal as read at start.
struct LoadedSessions {
    log: SessionLog,
    live: HashMap<String, Session>,
    /// The journal must be written anew from `live`.
    rewrite: bool,
    /// The map an earlier relay kept, to remove once that is done.
    legacy: Option<PathBuf>,
}

impl SessionLog {
    /// Loads the journal at `path` (and, once, the map an earlier relay
    /// kept at `legacy`), without the sessions expired by `now`: at most the
    /// last `window` bytes of it, so sessions opened before those ask for a
    /// new one.
    fn load(
        path: PathBuf,
        legacy: PathBuf,
        now: u64,
        window: u64,
    ) -> std::io::Result<LoadedSessions> {
        let legacy_len = match std::fs::metadata(&legacy) {
            Ok(m) => Some(m.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        // The map is older than the whole journal. When the journal's start is
        // not read, the line that ended one of the map's sessions may be
        // there, and the map alone would bring that session back.
        let whole_journal = match std::fs::metadata(&path) {
            Ok(m) => m.len() <= window,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
        };
        let mut live: HashMap<String, Session> = match legacy_len {
            // An unreadable file only costs clients a new session, and so
            // does one too large to hold.
            Some(n) if n <= window && whole_journal => {
                serde_json::from_slice(&std::fs::read(&legacy)?).unwrap_or_default()
            }
            _ => HashMap::new(),
        };
        let mut lines = 0;
        let loaded = journal::read_tail(&path, window, &mut |line: &[u8]| {
            lines += 1;
            match serde_json::from_slice::<SessionLine>(line) {
                Ok(SessionLine::Open { open, session }) => {
                    if session.expires > now {
                        live.insert(open, session);
                    }
                    true
                }
                Ok(SessionLine::End { end }) => {
                    live.remove(&end);
                    true
                }
                Err(_) => false,
            }
        })?;
        live.retain(|_, s| s.expires > now);
        let ended = bound_sessions(&mut live, None, MAX_SESSIONS, MAX_SESSION_BYTES);
        Ok(LoadedSessions {
            log: Self {
                path: Some(path),
                lines,
                ..Self::default()
            },
            rewrite: loaded.rewrite
                || loaded.bytes >= window
                || legacy_len.is_some()
                || !ended.is_empty(),
            live,
            legacy: legacy_len.map(|_| legacy),
        })
    }

    /// The journal lines for `lines` (empty in memory).
    fn append(&mut self, lines: &[SessionLine]) -> std::io::Result<Vec<u8>> {
        if self.path.is_none() {
            return Ok(Vec::new());
        }
        let mut buf = Vec::new();
        for l in lines {
            serde_json::to_writer(&mut buf, l)?;
            buf.push(b'\n');
        }
        self.lines += lines.len();
        Ok(buf)
    }

    /// Writes `live` as `open` lines.
    fn write_live(
        out: &mut dyn std::io::Write,
        live: &HashMap<String, Session>,
    ) -> std::io::Result<()> {
        for (hash, session) in live {
            serde_json::to_writer(
                &mut *out,
                &SessionLine::Open {
                    open: hash.clone(),
                    session: session.clone(),
                },
            )?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }

    /// The journal as it should be now (only `live`), for the writer
    /// thread.
    fn snapshot(
        &mut self,
        live: &HashMap<String, Session>,
    ) -> impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()> + Send {
        self.lines = live.len();
        let live = live.clone();
        move |out| Self::write_live(out, &live)
    }

    fn needs_compaction(&self, live: usize) -> bool {
        self.path.is_some() && self.lines > live.saturating_mul(2) + self.compact_slack
    }
}

/// [`DeviceError::Proof`] message: the proof's timestamp is outside the
/// allowed clock window.
pub const PROOF_STALE: &str = "the device clock is off or the proof is stale";
/// [`DeviceError::Proof`] message: the signature does not verify.
pub const PROOF_BAD_SIGNATURE: &str = "invalid device signature";
/// [`DeviceError::Proof`] message: the proof was already used.
pub const PROOF_REPLAYED: &str = "device proof already used";

/// Errors, mapped to HTTP statuses by the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceError {
    /// 400.
    Invalid(String),
    /// 401: bad proof.
    Proof(String),
    /// 403.
    Forbidden(String),
    /// 403: the caller's own device key was revoked or replaced. It never
    /// comes back. Said only once the key itself was proven.
    Revoked(String),
    /// 403: the account's sign-in is too old for this; signing in again
    /// makes it work.
    ReauthRequired(String),
    /// 404.
    NotFound,
    /// 404: no pending device shows this code.
    CodeNotFound,
    /// 404: no pairing request of the account matches.
    RequestNotFound,
    /// 404: the pairing request ran out before a decision.
    CodeExpired,
    /// 403: a device tried to decide its own request.
    SelfApproval,
    /// 403: the device's pairing request was denied. Registering again asks
    /// anew.
    Denied,
    /// 409.
    Conflict(String),
    /// 429: the account used too many device proofs in the last minutes.
    TooManyProofs,
    /// 500.
    Storage(String),
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m)
            | Self::Proof(m)
            | Self::Forbidden(m)
            | Self::Revoked(m)
            | Self::ReauthRequired(m)
            | Self::Conflict(m)
            | Self::Storage(m) => f.write_str(m),
            Self::NotFound => f.write_str("no such device"),
            Self::CodeNotFound => f.write_str(
                "no device is waiting with this code (codes expire after 10 minutes); \
                 approve by id instead (`cua devices approve <device id>`, ids in `cua devices ls`)",
            ),
            Self::RequestNotFound => f.write_str("no pairing request is waiting with this code"),
            Self::CodeExpired => f.write_str(
                "this pairing request expired; start pairing again on the new device",
            ),
            Self::SelfApproval => f.write_str("a device cannot decide its own pairing request"),
            Self::Denied => f.write_str("This pairing request was denied."),
            Self::TooManyProofs => f.write_str(
                "too many device sign-ins from this account; try again in a few minutes",
            ),
        }
    }
}

/// How a registration ended.
#[derive(Debug, Clone)]
pub struct Registered {
    /// The device.
    pub device: DeviceRecord,
    /// One-time code to confirm from an enrolled device (pending only).
    pub code: Option<String>,
    /// Older devices of the same machine this enrollment replaced.
    pub superseded: Vec<String>,
}

/// A device's registration request, its key already proven by the caller's
/// signature over [`register_message`].
#[derive(Debug, Clone, Default)]
pub struct Registration<'a> {
    /// Owning account.
    pub account: &'a str,
    /// User registering it.
    pub user: &'a str,
    /// Uncompressed P-256 public key, base64url.
    pub public_key: &'a str,
    /// Display name.
    pub name: &'a str,
    /// Operating system (`macos`, `windows`, `linux`).
    pub platform: &'a str,
    /// The machine id the device reports, if any.
    pub machine_id: Option<&'a str>,
    /// Signed timestamp.
    pub ts: u64,
    /// Signature over [`register_message`].
    pub sig: &'a str,
    /// Asks to enroll without an approval.
    pub bootstrap: bool,
    /// The account token's `auth_time`.
    pub auth_time: Option<u64>,
    /// The issuer verified the account's email.
    pub email_verified: bool,
    /// The account token's authentication context proves a second factor
    /// ([`crate::oidc::Identity::mfa`]).
    pub mfa: bool,
    /// The device is a phone: it reported a phone platform, or its sign-in
    /// token was issued to the phone app's client ([`crate::phone`]).
    pub phone: bool,
    /// What it states it can host (already checked).
    pub capabilities: Option<crate::phone::Capabilities>,
    /// The client address the request came from, trusted proxies resolved:
    /// remembered while the device waits for a decision.
    pub client_ip: Option<&'a str>,
}

/// Device store settings.
#[derive(Debug, Clone, Copy)]
pub struct DevicePolicy {
    /// Enrollment lifetime.
    pub ttl_secs: u64,
    /// Migration grace period (unenrolled access allowed, flagged).
    pub grace_secs: u64,
    /// Maximum `auth_time` age for a bootstrap enrollment.
    pub bootstrap_max_auth_age_secs: u64,
    /// Device session lifetime.
    pub session_ttl_secs: u64,
    /// Strict policy: a fresh sign-in enrolls only an account's first
    /// device, a re-key of a machine it already has, or (verified email) a
    /// sign-in proving MFA; other new devices need an approval. Off by
    /// default: a fresh sign-in enrolls any device of the account.
    pub require_approval: bool,
    /// Narrows [`Self::require_approval`] to phone-class devices (a device
    /// that reported a phone platform or whose sign-in token was issued to
    /// a phone client): every other device keeps the default policy. Has no
    /// effect unless `require_approval` is on.
    pub approval_phones_only: bool,
}

impl DevicePolicy {
    /// Reads `CUA_RELAY_DEVICE_REQUIRE_APPROVAL`: `true`/`on`/`yes`/`1` (every
    /// new device needs approval), `false`/`off`/`no`/`0` or empty (the
    /// default policy), or `phones` (approval only for phone-class devices).
    /// Returns `(require_approval, approval_phones_only)`; any other value is
    /// an error, never a silent "off".
    pub fn parse_approval(value: &str) -> Result<(bool, bool), String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" | "y" | "t" => Ok((true, false)),
            "false" | "off" | "no" | "0" | "n" | "f" | "" => Ok((false, false)),
            "phones" => Ok((true, true)),
            other => Err(format!(
                "CUA_RELAY_DEVICE_REQUIRE_APPROVAL={other:?}: use true, false or phones"
            )),
        }
    }

    /// Fails closed: the `phones` scope names no one unless phone support is
    /// on (`phone_clients`: `None` when `CUA_RELAY_PUSH` is off) and at least
    /// one phone client id is set, and a relay that would then approve
    /// nothing must not start.
    pub fn check_approval_scope(
        phones_only: bool,
        phone_clients: Option<&[String]>,
    ) -> Result<(), String> {
        if phones_only && phone_clients.is_none_or(<[String]>::is_empty) {
            return Err("CUA_RELAY_DEVICE_REQUIRE_APPROVAL=phones needs CUA_RELAY_PUSH=on and a non-empty CUA_RELAY_PHONE_CLIENTS; without phone clients it would require approval for no device".into());
        }
        Ok(())
    }

    /// Whether the strict policy applies to a device of this class.
    pub fn strict_for(&self, phone: bool) -> bool {
        self.require_approval && (phone || !self.approval_phones_only)
    }
}

impl Default for DevicePolicy {
    fn default() -> Self {
        Self {
            ttl_secs: 30 * 86_400,
            // Safe default: ended. The migration grace period (S3) is a
            // time-boxed exception for the rollout, not a steady state: a
            // stolen account token alone reaches every machine while it
            // runs. Set `CUA_RELAY_DEVICE_GRACE_DAYS` explicitly (and only
            // for the rollout window) to open one.
            grace_secs: 0,
            bootstrap_max_auth_age_secs: 600,
            session_ttl_secs: 3600,
            require_approval: false,
            approval_phones_only: false,
        }
    }
}

/// What [`DeviceStore::erase_account`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeviceErase {
    /// Device records deleted.
    pub devices: usize,
    /// Live sessions ended.
    pub sessions: usize,
    /// Audit entries dropped with the account's chain.
    pub audit_entries: usize,
    /// Entries of other accounts' chains rewritten to stop naming it.
    pub audit_rewritten: usize,
}

/// The device store.
#[derive(Debug)]
pub struct DeviceStore {
    /// The devices file, written off the request path.
    file: StateFile,
    /// The audit log journal.
    audit_file: StateFile,
    /// Erased accounts to take out of audit files that were set aside.
    archives: ArchiveErasures,
    /// The session journal.
    sessions_file: StateFile,
    policy: DevicePolicy,
    state: Mutex<State>,
    /// Live sessions by the SHA-256 of their token (never the token), and
    /// their journal (`<devices>`[`SESSIONS_FILE_SUFFIX`]).
    sessions: Mutex<(HashMap<String, Session>, SessionLog)>,
    /// Signed timestamps already used (replay guard).
    proofs: Mutex<Proofs>,
    /// Last recorded access per (account, actor, machine).
    throttle: Mutex<HashMap<String, u64>>,
    /// HMAC key for the audit hash chain (S9): random per process for an
    /// in-memory store, loaded or created (0600, next to the devices file)
    /// for a persisted one.
    audit_key: [u8; 32],
    /// Locked after `state` when both are needed.
    audit: Mutex<AuditLog>,
    /// Where write failures are counted and reported.
    storage: Arc<Storage>,
    /// Tests: pinned Unix-seconds clock so expiry never races wall time.
    #[cfg(test)]
    clock: Mutex<Option<u64>>,
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    out
}

/// A proof whose signature and time are right, not yet marked as used: the
/// hash it is remembered by.
#[must_use = "a proof that is not recorded can be used again"]
#[derive(Clone, Copy)]
struct Proof([u8; 32]);

/// The device proofs used within the time their timestamp is accepted. Only
/// proofs of devices that passed every other check get in. They are never
/// forgotten early, since a forgotten one could be replayed: an account that
/// uses too many is refused more, and only that account.
#[derive(Debug, Default)]
struct Proofs {
    used: HashSet<[u8; 32]>,
    /// How many of them each account used, by the hash of its id.
    by_account: HashMap<[u8; 32], usize>,
    /// When each can be forgotten, its account and itself, oldest first.
    /// Recording one drops those that are due, so expiry costs each proof
    /// once and never a pass over all of them.
    expiry: VecDeque<(u64, [u8; 32], [u8; 32])>,
}

impl Proofs {
    /// Marks `proof` as used by `account` at `now`; an error if it was
    /// already, or if the account is at its limit.
    fn record(
        &mut self,
        account: &str,
        proof: Proof,
        now: u64,
        per_account: usize,
        total: usize,
    ) -> Result<(), DeviceError> {
        while let Some((due, who, used)) = self.expiry.front().copied() {
            if due > now {
                break;
            }
            self.expiry.pop_front();
            self.used.remove(&used);
            if let Some(n) = self.by_account.get_mut(&who) {
                *n -= 1;
                if *n == 0 {
                    self.by_account.remove(&who);
                }
            }
        }
        if self.used.contains(&proof.0) {
            return Err(DeviceError::Proof(PROOF_REPLAYED.into()));
        }
        let who = sha256(account.as_bytes());
        let own = self.by_account.get(&who).copied().unwrap_or(0);
        let accounts = self.by_account.len() + usize::from(own == 0);
        let share = (total / accounts).max(1);
        if own >= per_account || (self.used.len() >= total && own >= share) {
            return Err(DeviceError::TooManyProofs);
        }
        self.used.insert(proof.0);
        *self.by_account.entry(who).or_default() += 1;
        self.expiry
            .push_back((now + 2 * PROOF_SKEW_SECS + 1, who, proof.0));
        Ok(())
    }
}

fn random_audit_key() -> [u8; 32] {
    use rand::RngCore as _;
    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    key
}

/// The audit key next to `devices_path` (created 0600 on first use).
fn load_or_create_audit_key(devices_path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let key_path = PathBuf::from(format!("{}.audit-key", devices_path.display()));
    match std::fs::read(&key_path) {
        Ok(raw) => {
            return raw.try_into().map_err(|raw: Vec<u8>| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "audit key {} is {} bytes, not 32",
                        key_path.display(),
                        raw.len()
                    ),
                )
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Every recorded entry verifies under the key that is there: an
        // unreadable one is never replaced.
        Err(e) => return Err(e),
    }
    let key = random_audit_key();
    write_private(&key_path, &key)?;
    Ok(key)
}

fn new_code() -> String {
    use rand::Rng as _;
    // No 0/O, 1/I/L: read aloud or typed from another screen.
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rngs::OsRng;
    let mut code = String::with_capacity(9);
    for i in 0..8 {
        if i == 4 {
            code.push('-');
        }
        code.push(ALPHABET[rng.gen_range(0..ALPHABET.len())] as char);
    }
    code
}

fn normalize_code(code: &str) -> String {
    let compact: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if compact.len() == 8 {
        format!("{}-{}", &compact[..4], &compact[4..])
    } else {
        compact
    }
}

fn new_session_token() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("cds_{}", b64().encode(bytes))
}

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A reported platform: a short lower-case word (`macos`, `windows`,
/// `linux`), else empty.
fn clean_platform(platform: &str) -> String {
    let p = platform.trim().to_ascii_lowercase();
    if p.len() <= 16 && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        p
    } else {
        String::new()
    }
}

impl DeviceStore {
    /// An in-memory store whose grace period starts now.
    pub fn in_memory(policy: DevicePolicy) -> Self {
        Self::with_state(
            None,
            policy,
            State {
                grace_started_at: now_secs(),
                ..State::default()
            },
            random_audit_key(),
            AuditLog::in_memory(),
            Arc::default(),
        )
        .expect("nothing is read from disk")
    }

    /// An in-memory store with its clock and grace start pinned to `now`
    /// (Unix seconds), so tests advance time explicitly instead of racing the
    /// wall clock.
    #[cfg(test)]
    pub(crate) fn in_memory_at(policy: DevicePolicy, now: u64) -> Self {
        let mut store = Self::with_state(
            None,
            policy,
            State {
                grace_started_at: now,
                ..State::default()
            },
            random_audit_key(),
            AuditLog::in_memory(),
            Arc::default(),
        )
        .expect("nothing is read from disk");
        *store.clock.get_mut().expect("clock") = Some(now);
        store
    }

    fn now(&self) -> u64 {
        #[cfg(test)]
        {
            if let Some(now) = *self.clock.lock().expect("clock") {
                return now;
            }
        }
        now_secs()
    }

    /// Advances a pinned test clock by `secs` seconds and returns the new time.
    #[cfg(test)]
    pub(crate) fn advance_now(&self, secs: u64) -> u64 {
        let mut clock = self.clock.lock().expect("clock");
        let next = clock
            .expect("test clock must be pinned with in_memory_at")
            .saturating_add(secs);
        *clock = Some(next);
        next
    }

    fn with_state(
        path: Option<PathBuf>,
        policy: DevicePolicy,
        state: State,
        audit_key: [u8; 32],
        audit: AuditLog,
        storage: Arc<Storage>,
    ) -> std::io::Result<Self> {
        let segment = audit.limits.segment;
        let sibling = |suffix: &str| {
            path.as_ref()
                .map(|p| PathBuf::from(format!("{}{suffix}", p.display())))
        };
        Ok(Self {
            file: StateFile::new(path.clone(), store::DEVICES, storage.clone()),
            audit_file: StateFile::journal(
                sibling(AUDIT_FILE_SUFFIX),
                segment,
                store::AUDIT,
                storage.clone(),
            ),
            archives: ArchiveErasures::open(
                sibling(crate::archive_erasure::FILE_SUFFIX),
                sibling(AUDIT_FILE_SUFFIX),
                audit_key,
                storage.clone(),
            )?,
            sessions_file: StateFile::new(
                sibling(SESSIONS_FILE_SUFFIX),
                store::SESSIONS,
                storage.clone(),
            ),
            policy,
            state: Mutex::new(state),
            sessions: Mutex::default(),
            proofs: Mutex::default(),
            throttle: Mutex::default(),
            audit_key,
            audit: Mutex::new(audit),
            storage,
            #[cfg(test)]
            clock: Mutex::new(None),
        })
    }

    /// Loads (or starts, recording the start of the grace period) the store
    /// persisted at `path`, with its audit log next to it
    /// (`<path>`[`AUDIT_FILE_SUFFIX`]). Temp files an interrupted write left
    /// behind are removed first. An audit log still kept inside the devices
    /// file (earlier relays) is moved to the audit log file.
    pub fn open(path: PathBuf, policy: DevicePolicy) -> std::io::Result<Self> {
        Self::open_with(path, policy, Arc::default())
    }

    /// [`DeviceStore::open`], reporting writes to `storage`.
    pub fn open_with(
        path: PathBuf,
        policy: DevicePolicy,
        storage: Arc<Storage>,
    ) -> std::io::Result<Self> {
        Self::open_limited(path, policy, storage, AuditLimits::default())
    }

    fn open_limited(
        path: PathBuf,
        policy: DevicePolicy,
        storage: Arc<Storage>,
        limits: AuditLimits,
    ) -> std::io::Result<Self> {
        // Also covers the audit log's temps (`.<name>.audit.jsonl.*.tmp`).
        remove_stale_temps(&path)?;
        let stored = match std::fs::File::open(&path) {
            // Streamed: an earlier relay's file also holds the audit logs.
            Ok(file) => serde_json::from_reader::<_, StoredState>(std::io::BufReader::new(file))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StoredState::default(),
            Err(e) => return Err(e),
        };
        let StoredState {
            grace_started_at,
            mut devices,
            requests,
            audit: LegacyAudit(legacy_audit),
        } = stored;
        // A device enrolled as an iPhone, iPad or Android before phones were a
        // class has no mark: it is a phone all the same. Marked here, and
        // written back below, so no later code has to ask the platform.
        let mut backfilled = false;
        for d in devices.values_mut() {
            if !d.phone && crate::phone::platform_is_phone(&d.platform) {
                d.phone = true;
                backfilled = true;
            }
        }
        let state = State {
            grace_started_at,
            devices,
            requests,
            pending_audit: Vec::new(),
        };
        let fresh = state.grace_started_at == 0;
        let audit_key = load_or_create_audit_key(&path)?;
        let audit_path = AuditLog::path_for(&path);
        let moved = legacy_audit.is_some();
        let (audit, rewrite) = if let Some(mut audit) = legacy_audit {
            // S9 landed after accounts already had audit history: migrate a
            // pre-chain log (see `migrate_legacy_audit`) instead of failing
            // to deserialize it and refusing to start.
            migrate_legacy_audit(&mut audit.logs, &audit_key);
            audit.recount();
            audit.limits = limits;
            if audit.entries > limits.entries || audit.bytes > limits.bytes {
                audit.evict();
            }
            // The devices file is the source until it is rewritten below
            // without the log, so a crash in between repeats this move
            // rather than losing or doubling entries. It replaces the audit
            // log file, unless that one is too large to be a repeat's.
            journal::set_aside_oversized(&audit_path, limits.segment)?;
            audit.path = Some(audit_path);
            (audit, true)
        } else {
            let (audit, loaded) = AuditLog::load(audit_path, limits)?;
            (audit, loaded.rewrite)
        };
        let sessions = SessionLog::load(
            PathBuf::from(format!("{}{SESSIONS_FILE_SUFFIX}", path.display())),
            PathBuf::from(format!("{}{LEGACY_SESSIONS_FILE_SUFFIX}", path.display())),
            now_secs(),
            SESSIONS_READ_BYTES,
        )?;
        let mut store = Self::with_state(Some(path), policy, state, audit_key, audit, storage)?;
        *store.sessions.get_mut().expect("sessions") = (sessions.live, sessions.log);
        // At start, before anything is served. A volume too full for these
        // two does not stop the relay: the failure is reported, memory has
        // the content, and the next change writes the file again.
        if rewrite {
            let written = {
                let mut audit = store.audit.lock().expect("audit");
                store.audit_file.replace(audit.snapshot())
            };
            if let Err(e) = written.wait_blocking() {
                if moved {
                    // The devices file still has the only copy.
                    return Err(e.into());
                }
                tracing::warn!(error = %e, "audit log not rewritten at start");
            }
        }
        if sessions.rewrite {
            let written = {
                let mut guard = store.sessions.lock().expect("sessions");
                let (live, log) = &mut *guard;
                store.sessions_file.replace(log.snapshot(live))
            };
            match (written.wait_blocking(), sessions.legacy) {
                (Ok(()), Some(legacy)) => std::fs::remove_file(legacy)?,
                (Ok(()), None) => {}
                (Err(e), _) => {
                    tracing::warn!(error = %e, "device session journal not rewritten at start");
                }
            }
        }
        if fresh || moved || backfilled {
            let written = {
                let mut state = store.state.lock().expect("devices");
                if fresh {
                    state.grace_started_at = now_secs();
                }
                store.persist(&state)
            };
            // At start, before anything is served.
            written.wait_blocking()?;
        }
        Ok(store)
    }

    /// The policy.
    pub fn policy(&self) -> DevicePolicy {
        self.policy
    }

    /// When unenrolled access stops being let through.
    pub fn enforce_after(&self) -> u64 {
        self.state
            .lock()
            .expect("devices")
            .grace_started_at
            .saturating_add(self.policy.grace_secs)
    }

    /// Whether the migration grace period is still running.
    pub fn in_grace(&self, now: u64) -> bool {
        now < self.enforce_after()
    }

    /// Enrolled device ids at `now` and whether the migration grace period is
    /// still running (one lock, no full record clones).
    pub(crate) fn enrolled_snapshot(&self, now: u64) -> (HashSet<String>, bool) {
        let state = self.state.lock().expect("devices");
        let in_grace = now
            < state
                .grace_started_at
                .saturating_add(self.policy.grace_secs);
        let enrolled = state
            .devices
            .iter()
            .filter(|(_, r)| r.state(now) == DeviceState::Enrolled)
            .map(|(id, _)| id.clone())
            .collect();
        (enrolled, in_grace)
    }

    /// Inserts a device record directly (tests).
    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, record: DeviceRecord) {
        self.state
            .lock()
            .expect("devices")
            .devices
            .insert(record.id.clone(), record);
    }

    /// Queues the devices file's new content (compact JSON, streamed by the
    /// writer thread to a temp file that replaces it). Never blocks on the
    /// disk.
    fn persist(&self, state: &State) -> Durable {
        if !self.file.is_persisted() {
            return Durable::ready();
        }
        let snapshot = State {
            grace_started_at: state.grace_started_at,
            devices: state.devices.clone(),
            requests: state.requests.clone(),
            pending_audit: Vec::new(),
        };
        self.file.replace(move |out| {
            serde_json::to_writer(&mut *out, &snapshot).map_err(std::io::Error::other)
        })
    }

    /// Waits until the devices file, the audit log and the session journal
    /// hold every change made so far (tests).
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        for f in [&self.file, &self.audit_file, &self.sessions_file] {
            assert!(f.flush_blocking(std::time::Duration::from_secs(10)));
        }
        self.archives.flush();
    }

    /// Holds the devices file's writer as a hung disk would (tests).
    #[cfg(all(test, feature = "hosted"))]
    pub(crate) fn stall_devices(&self) -> crate::persist::StallGuard<'_> {
        self.file.stall()
    }

    /// Holds the session journal's writer as a hung disk would (tests).
    #[cfg(test)]
    pub(crate) fn stall_sessions(&self) -> crate::persist::StallGuard<'_> {
        self.sessions_file.stall()
    }

    /// Holds the audit log's writer as a hung disk would (tests).
    #[cfg(test)]
    pub(crate) fn stall_audit(&self) -> crate::persist::StallGuard<'_> {
        self.audit_file.stall()
    }

    /// Whether the devices file, the audit log and the session journal are
    /// writable: no write of theirs failed lately without a successful one
    /// since (true for an in-memory store). Audit events are written all
    /// the time, so this tracks the state volume within moments of it
    /// filling up or going read-only.
    pub fn writes_ok(&self) -> bool {
        [store::DEVICES, store::AUDIT, store::SESSIONS]
            .iter()
            .all(|s| self.storage.store_ok(s))
    }

    /// Applies `change` to a copy of the state, makes it current and
    /// waits (with no lock held, never blocking a worker) until it is on
    /// disk; then records the audit events `change` queued. On a failed
    /// write the change is undone (unless another change replaced it since)
    /// and the caller gets the error.
    async fn mutate<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<T, DeviceError>,
    ) -> Result<T, DeviceError> {
        let now = self.now();
        let (out, events, undo, undo_requests, durable) = {
            let mut state = self.state.lock().expect("devices");
            let mut next = state.clone();
            let out = change(&mut next)?;
            next.prune_requests(now);
            let events = std::mem::take(&mut next.pending_audit);
            let undo = MapUndo::diff(&state.devices, &next.devices);
            let undo_requests = MapUndo::diff(&state.requests, &next.requests);
            let durable = if undo.is_empty()
                && undo_requests.is_empty()
                && next.grace_started_at == state.grace_started_at
            {
                Durable::ready()
            } else {
                self.persist(&next)
            };
            *state = next;
            (out, events, undo, undo_requests, durable)
        };
        if let Err(e) = durable.await {
            let mut state = self.state.lock().expect("devices");
            // Re-queued only if a later write may carry the change.
            let undone = undo.undo(&mut state.devices) | undo_requests.undo(&mut state.requests);
            if undone && self.file.last_ok() {
                self.persist(&state).detach();
            }
            return Err(DeviceError::Storage(e.to_string()));
        }
        for (account, event) in events {
            self.audit(&account, event);
        }
        Ok(out)
    }

    /// Queues `event` for `account`'s audit log, recorded once the change
    /// in progress is persisted.
    fn push_audit(state: &mut State, account: &str, event: AuditEvent) {
        state.pending_audit.push((account.to_owned(), event));
    }

    /// Records `event` in `account`'s audit log and queues its line for
    /// the writer thread (never waits for the disk). A failed write is
    /// logged as `state persist failed`, store `audit`; the event stays in
    /// memory and the next event replaces the files with what memory keeps
    /// (bounded), so the chain on disk never has a gap.
    pub fn audit(&self, account: &str, event: AuditEvent) {
        let mut audit = self.audit.lock().expect("audit");
        let line = match audit.append(account, event, &self.audit_key) {
            Ok(Some(line)) => line,
            Ok(None) => return,
            Err(e) => {
                self.storage.failed(store::AUDIT, &e.to_string());
                self.storage.audit_dropped();
                return;
            }
        };
        // Queued under the audit lock, so the file follows the chain's
        // order; written by the writer thread.
        if self.audit_file.append(&line).is_err() {
            self.audit_file.replace(audit.snapshot()).detach();
        }
    }

    /// Forgets the pairing requests that ran out, with the address they came
    /// from, when no other change did so already.
    fn expire_requests(&self) {
        let mut state = self.state.lock().expect("devices");
        let before = state.requests.len();
        state.prune_requests(self.now());
        if state.requests.len() != before {
            self.persist(&state).detach();
        }
    }

    /// Drops audit entries older than `days` (0: keep them until the count
    /// limit trims them) from memory and from the audit file. Returns how
    /// many were dropped. Pairing requests that ran out go too. Called at start and then hourly.
    pub fn trim_audit(&self, days: u64) -> usize {
        self.expire_requests();
        self.archives.inner.resume();
        if days == 0 {
            return 0;
        }
        let cutoff = self.now().saturating_sub(days.saturating_mul(86_400));
        let mut audit = self.audit.lock().expect("audit");
        let dropped = audit.trim_before(cutoff);
        // The files may hold expired lines memory trimmed long ago.
        let expired_on_disk = audit.oldest_on_disk.is_some_and(|ts| ts < cutoff);
        // An earlier sweep's write may have failed, and with it the removal
        // of lines neither memory nor `oldest_on_disk` knows of any more.
        let rewrite = dropped > 0 || expired_on_disk || !self.audit_file.last_ok();
        if rewrite && audit.path.is_some() {
            self.audit_file.replace(audit.snapshot()).detach();
        }
        dropped
    }

    /// Records `event` unless the same `key` was recorded within
    /// [`ACCESS_AUDIT_INTERVAL_SECS`].
    pub fn audit_throttled(&self, key: &str, account: &str, event: AuditEvent) {
        let now = self.now();
        {
            let mut seen = self.throttle.lock().expect("throttle");
            if !journal::throttle(
                &mut seen,
                key,
                now,
                ACCESS_AUDIT_INTERVAL_SECS,
                MAX_THROTTLED,
            ) {
                return;
            }
        }
        self.audit(account, event);
    }

    /// `account`'s audit log, hash-chained entries, newest last (at most
    /// `limit`; S9).
    pub fn audit_log(&self, account: &str, limit: usize) -> Vec<AuditEntry> {
        let audit = self.audit.lock().expect("audit");
        let log = audit.logs.get(account).map(Vec::as_slice).unwrap_or(&[]);
        log[log.len().saturating_sub(limit)..].to_vec()
    }

    /// Verifies `account`'s full retained audit chain (S9). `Ok(())` for an
    /// empty log.
    pub fn verify_audit_chain(&self, account: &str) -> Result<(), ChainBroken> {
        let audit = self.audit.lock().expect("audit");
        let log = audit.logs.get(account).map(Vec::as_slice).unwrap_or(&[]);
        verify_audit_chain(log, &self.audit_key)
    }

    /// A device by id.
    pub fn get(&self, id: &str) -> Option<DeviceRecord> {
        self.state.lock().expect("devices").devices.get(id).cloned()
    }

    /// `account`'s devices: revoked ones included, those a newer key of the
    /// same machine replaced left out (the audit log keeps them).
    pub fn list(&self, account: &str) -> Vec<DeviceRecord> {
        self.state
            .lock()
            .expect("devices")
            .devices
            .values()
            .filter(|d| d.account == account && d.superseded_by.is_none())
            .cloned()
            .collect()
    }

    fn has_enrolled(state: &State, account: &str, now: u64, strong_only: bool) -> bool {
        state.devices.values().any(|d| {
            d.account == account
                && d.state(now) == DeviceState::Enrolled
                && (d.strong || !strong_only)
        })
    }

    /// Checks a proof's time and signature. It counts as used only once
    /// [`Self::use_proof`] records it, after every other check of the
    /// request.
    fn check_proof(
        &self,
        key: &[u8],
        message: &str,
        ts: u64,
        sig: &str,
    ) -> Result<Proof, DeviceError> {
        let now = self.now();
        if ts.abs_diff(now) > PROOF_SKEW_SECS {
            return Err(DeviceError::Proof(PROOF_STALE.into()));
        }
        if !verify(key, message, sig) {
            return Err(DeviceError::Proof(PROOF_BAD_SIGNATURE.into()));
        }
        // Keyed by the signature's `r` (the first half): an ECDSA signature
        // has a second valid form with the same `r`, so the whole signature
        // would not catch a replay of that form.
        let raw = b64().decode(sig.trim()).unwrap_or_default();
        let r = &raw[..raw.len().min(32)];
        Ok(Proof(sha256(r)))
    }

    /// Records `proof` as used by `account`, or refuses it when it was.
    fn use_proof(&self, account: &str, proof: Proof) -> Result<(), DeviceError> {
        let now = self.now();
        self.proofs.lock().expect("proofs").record(
            account,
            proof,
            now,
            MAX_PROOFS_PER_ACCOUNT,
            MAX_PROOFS,
        )
    }

    /// Revokes `account`'s other live devices on `machine` as superseded by
    /// `by` (a re-key of that machine), recording each; returns their ids.
    fn supersede(
        state: &mut State,
        account: &str,
        by: &str,
        machine: Option<&str>,
        now: u64,
    ) -> Vec<String> {
        let Some(machine) = machine else {
            return Vec::new();
        };
        let mut replaced = Vec::new();
        for d in state.devices.values_mut() {
            if d.account == account
                && d.id != by
                && d.revoked_at.is_none()
                && d.machine.as_deref() == Some(machine)
            {
                d.revoked_at = Some(now);
                d.superseded_by = Some(by.to_owned());
                d.code_sha256 = None;
                d.code_expires = None;
                replaced.push((d.id.clone(), d.name.clone()));
            }
        }
        for (id, name) in &replaced {
            Self::push_audit(
                state,
                account,
                AuditEvent::at("device_rekeyed", now)
                    .device(Some(by))
                    .subject(id.clone())
                    .detail(format!("replaced {name} on the same computer")),
            );
        }
        replaced.into_iter().map(|(id, _)| id).collect()
    }

    fn end_sessions(&self, devices: &[String]) {
        if devices.is_empty() {
            return;
        }
        let mut guard = self.sessions.lock().expect("sessions");
        let (sessions, log) = &mut *guard;
        let ended: Vec<SessionLine> = sessions
            .iter()
            .filter(|(_, s)| devices.contains(&s.device))
            .map(|(h, _)| SessionLine::End { end: h.clone() })
            .collect();
        sessions.retain(|_, s| !devices.contains(&s.device));
        if !ended.is_empty() {
            self.journal_sessions(sessions, log, &ended);
        }
    }

    /// Queues lines for the session journal, or the whole journal when it
    /// grew or its writer asks for a rewrite (best effort: a lost write
    /// only means clients open new sessions after the next restart, and an
    /// ended device's sessions are refused anyway).
    fn journal_sessions(
        &self,
        sessions: &HashMap<String, Session>,
        log: &mut SessionLog,
        lines: &[SessionLine],
    ) {
        if log.path.is_none() {
            return;
        }
        let bytes = match log.append(lines) {
            Ok(b) => b,
            Err(e) => {
                self.storage.failed(store::SESSIONS, &e.to_string());
                return;
            }
        };
        if log.needs_compaction(sessions.len()) || self.sessions_file.append(&bytes).is_err() {
            self.sessions_file.replace(log.snapshot(sessions)).detach();
        }
    }

    /// Registers (or re-registers) a device, its key proven by `r.sig` over
    /// [`register_message`].
    ///
    /// - A revoked key never comes back.
    /// - `bootstrap` asks to enroll without an approval. A fresh sign-in
    ///   (`auth_time` within the bootstrap window) grants it for any device
    ///   of the account; under [`DevicePolicy::require_approval`] only for
    ///   the account's first device (while no device enrolled through a
    ///   real second factor exists), a re-key of a known machine, or a
    ///   verified email with MFA. During the migration grace period an
    ///   account with no enrolled device bootstraps without one.
    /// - A fresh sign-in newer than an enrolled device's enrollment
    ///   re-verifies it; otherwise an enrolled device stays as it is.
    /// - Else the device is (again) pending with a fresh one-time code.
    ///
    /// An enrollment replaces the older devices of the same machine.
    pub async fn register(&self, r: &Registration<'_>) -> Result<Registered, DeviceError> {
        let account = r.account;
        let raw = decode_public_key(r.public_key).map_err(DeviceError::Invalid)?;
        let id = device_id(&raw);
        let proof = self.check_proof(&raw, &register_message(&id, r.ts), r.ts, r.sig)?;
        let now = self.now();
        let name = clean_name(r.name);
        let grace = self.in_grace(now);
        let policy = self.policy;
        let machine = r.machine_id.and_then(|m| machine_key(account, m));
        let out = self.mutate(|state| {
            if let Some(existing) = state.devices.get(&id) {
                if existing.account != account {
                    return Err(DeviceError::Conflict(
                        "this device key belongs to another account".into(),
                    ));
                }
                if existing.state(now) == DeviceState::Revoked {
                    return Err(DeviceError::Revoked(match &existing.superseded_by {
                        Some(by) => format!(
                            "this device key was replaced by {by} on the same computer; create a new device key to enroll again"
                        ),
                        None => {
                            "this device was revoked; create a new device key to enroll again".into()
                        }
                    }));
                }
            } else {
                // A device that never got enrolled and whose code has run out
                // holds nothing: a stolen token cannot lock the owner out of
                // registering their own by piling up junk. Devices waiting for
                // approval (a live code) are few.
                let held = |d: &&DeviceRecord| {
                    d.account == account
                        && d.revoked_at.is_none()
                        && (d.enrolled_at.is_some() || d.code_expires.is_some_and(|e| e > now))
                };
                if state.devices.values().filter(held).count() >= MAX_DEVICES_PER_ACCOUNT {
                    return Err(DeviceError::Forbidden(format!(
                        "an account may register at most {MAX_DEVICES_PER_ACCOUNT} devices; revoke one first"
                    )));
                }
            }
            // The device may register for this account: now the proof counts.
            self.use_proof(account, proof)?;
            // Registering again asks anew: an earlier denial is over.
            state.requests.remove(&id);
            let fresh = !state.devices.contains_key(&id);
            let mut device = state.devices.get(&id).cloned().unwrap_or(DeviceRecord {
                id: id.clone(),
                account: account.to_owned(),
                user: r.user.to_owned(),
                name: if name.is_empty() {
                    "Unnamed device".into()
                } else {
                    name.clone()
                },
                public_key: r.public_key.trim().to_owned(),
                created_at: now,
                enrolled_at: None,
                enrolled_until: None,
                enrolled_by: None,
                revoked_at: None,
                superseded_by: None,
                machine: None,
                strong: false,
                last_seen: None,
                platform: String::new(),
                phone: false,
                capabilities: None,
                code_sha256: None,
                code_expires: None,
            });
            // What an enrolled device is (its name and platform, so its class)
            // is fixed once it is enrolled: registering again with a stale
            // token cannot relabel it. Renaming is `rename`.
            let settled = !fresh && device.state(now) == DeviceState::Enrolled;
            if !settled {
                if !name.is_empty() {
                    device.name = name.clone();
                }
                let platform = clean_platform(r.platform);
                if !platform.is_empty() {
                    device.platform = platform;
                }
                if r.capabilities.is_some() {
                    device.capabilities = r.capabilities.clone();
                }
            }
            if r.phone {
                // Sticky: a phone never becomes a computer by registering again.
                device.phone = true;
            }
            if machine.is_some() {
                device.machine = machine.clone();
            }
            if fresh {
                Self::push_audit(
                    state,
                    account,
                    AuditEvent::at("device_registered", now)
                        .device(Some(&id))
                        .detail(device.name.clone()),
                );
            }
            let fresh_sign_in = r.auth_time.filter(|t| {
                *t <= now + PROOF_SKEW_SECS
                    && now.saturating_sub(*t) <= policy.bootstrap_max_auth_age_secs
            });
            let enrolled = device.state(now) == DeviceState::Enrolled;
            if enrolled {
                // A sign-in newer than the enrollment re-verifies it.
                let reverify = r.bootstrap
                    && fresh_sign_in.is_some_and(|t| t > device.enrolled_at.unwrap_or(0));
                if !reverify {
                    state.devices.insert(id.clone(), device.clone());
                    return Ok(Registered {
                        device,
                        code: None,
                        superseded: Vec::new(),
                    });
                }
            }
            // The same machine already has a device that was let in on this
            // account: a re-key (another build kept its own key, or the old
            // one was lost), not a new device, so it needs no extra proof
            // (S4). One still waiting for approval vouches for nothing.
            let is_rekey = machine.as_deref().is_some_and(|m| {
                state
                    .devices
                    .values()
                    .any(|d| d.account == account && d.id != id && d.revoked_at.is_none() && d.enrolled_at.is_some() && d.machine.as_deref() == Some(m))
            });
            // A brand-new device of an account that already has an enrolled
            // device: never enrolled before, not a re-key of a known machine.
            let new_device = device.enrolled_at.is_none()
                && !is_rekey
                && Self::has_enrolled(state, account, now, false);
            // By default a fresh sign-in (plus the key proof checked above)
            // enrolls any device of the account, the way signing in adds a
            // device to a tailnet: account compromise is sign-in
            // compromise, and a refreshed / long-lived token never counts
            // as fresh. Under the strict policy (`require_approval`) it
            // enrolls only: the first device (while no device enrolled
            // through a real second factor exists, so an owner can recover
            // from devices someone enrolled on the grace period's word, and
            // revoke them); a re-key of an already-enrolled machine; and,
            // for a brand-new device on an account that already has a
            // strong enrolled device, a token that also proves a second
            // factor (`Identity::mfa`) with a verified email (S4). The
            // other route for a brand-new device is an approval from an
            // enrolled device ([`Self::approve`]). The grace period
            // bootstraps only an account's very first device.
            let by = if !r.bootstrap {
                None
            } else if fresh_sign_in.is_some()
                && (!policy.strict_for(device.is_phone())
                    || enrolled
                    || is_rekey
                    || !Self::has_enrolled(state, account, now, true)
                    || (r.email_verified && r.mfa))
            {
                Some(BY_FRESH_SIGN_IN)
            } else if grace && !Self::has_enrolled(state, account, now, false) {
                Some(BY_GRACE)
            } else {
                None
            };
            if let Some(by) = by {
                device.enrolled_at = Some(now);
                device.enrolled_until = Some(now + policy.ttl_secs);
                device.enrolled_by = Some(by.into());
                device.strong = by == BY_FRESH_SIGN_IN;
                device.code_sha256 = None;
                device.code_expires = None;
                Self::push_audit(
                    state,
                    account,
                    AuditEvent::at("device_enrolled", now)
                        .device(Some(&id))
                        .subject(by)
                        .detail(match (by, enrolled, new_device) {
                            (BY_FRESH_SIGN_IN, true, _) => "re-verified by fresh sign-in",
                            (BY_FRESH_SIGN_IN, false, true) => {
                                "enrolled by fresh sign-in (new device of the account)"
                            }
                            (BY_FRESH_SIGN_IN, false, false) => "enrolled by fresh sign-in",
                            _ => "enrolled during the grace period",
                        }),
                );
                state.devices.insert(id.clone(), device.clone());
                let superseded = Self::supersede(
                    state,
                    account,
                    &id,
                    device.machine.as_deref(),
                    now,
                );
                return Ok(Registered {
                    device,
                    code: None,
                    superseded,
                });
            }
            // The device ends up waiting, whatever it asked for: `bootstrap`
            // that was not granted, and a key registered earlier whose code
            // ran out, count like any other.
            let waiting = state
                .devices
                .values()
                .filter(|d| {
                    d.account == account
                        && d.id != id
                        && d.revoked_at.is_none()
                        && d.enrolled_at.is_none()
                        && d.code_expires.is_some_and(|e| e > now)
                })
                .count();
            if device.enrolled_at.is_none() && waiting >= MAX_WAITING_PER_ACCOUNT {
                return Err(DeviceError::Forbidden(format!(
                    "{MAX_WAITING_PER_ACCOUNT} phones and computers are already waiting for approval; approve or revoke one, or wait ten minutes"
                )));
            }
            let code = new_code();
            device.code_sha256 = Some(sha256_hex(&code));
            device.code_expires = Some(now + CODE_TTL_SECS);
            state.devices.insert(id.clone(), device.clone());
            state.requests.insert(
                id.clone(),
                PairingRequest {
                    requested_ip: r.client_ip.map(str::to_owned),
                    denied_at: None,
                },
            );
            Ok(Registered {
                device,
                code: Some(code),
                superseded: Vec::new(),
            })
        }).await?;
        self.end_sessions(&out.superseded);
        Ok(out)
    }

    /// `approver` (an enrolled device of `account`) approves the pending or
    /// expired device named by `code` or `target`. A code that is a device
    /// id (`dev_…`) names that device.
    pub async fn approve(
        &self,
        account: &str,
        approver: &str,
        code: Option<&str>,
        target: Option<&str>,
        step_up: bool,
    ) -> Result<DeviceRecord, DeviceError> {
        let now = self.now();
        let ttl = self.policy.ttl_secs;
        let (code, target) = match (code.map(str::trim), target) {
            (Some(c), None) if c.starts_with(DEVICE_ID_PREFIX) => (None, Some(c)),
            (c, t) => (c, t),
        };
        let (approved, superseded) = self.mutate(|state| {
            let approving = state
                .devices
                .get(approver)
                .filter(|d| d.account == account && d.state(now) == DeviceState::Enrolled)
                .ok_or_else(|| DeviceError::Forbidden("approve from an enrolled device".into()))?;
            let approving = approving.clone();
            let id = match (code, target) {
                (Some(code), _) => {
                    let hash = sha256_hex(&normalize_code(code));
                    state
                        .devices
                        .values()
                        .find(|d| {
                            d.account == account
                                && d.code_sha256.as_deref() == Some(hash.as_str())
                                && d.code_expires.is_some_and(|e| e > now)
                        })
                        .map(|d| d.id.clone())
                        .ok_or(DeviceError::CodeNotFound)?
                }
                (None, Some(target)) => target.trim().to_owned(),
                (None, None) => {
                    return Err(DeviceError::Invalid("give a code or a device id".into()))
                }
            };
            if id == approving.id {
                return Err(DeviceError::Forbidden(
                    "a device cannot approve itself".into(),
                ));
            }
            let approver_is_phone = approving.is_phone();
            let denied = state.denied(&id);
            let device = state
                .devices
                .get(&id)
                .filter(|d| d.account == account)
                .ok_or(DeviceError::NotFound)?;
            // A phone is a smaller kind of device: it cannot enroll a computer
            // (a stolen phone must not be able to make itself a full device).
            if approver_is_phone && !device.is_phone() {
                return Err(DeviceError::Forbidden(PHONE_APPROVES_COMPUTER.into()));
            }
            // A stolen, unlocked phone must not be able to enroll more
            // devices on its own: approving from a phone needs a sign-in made
            // just now (the token's `auth_time`).
            if approver_is_phone && !step_up {
                return Err(DeviceError::ReauthRequired(
                    "approving a phone or computer from a phone needs you to sign in again just now".into(),
                ));
            }
            match device.state(now) {
                DeviceState::Revoked => {
                    return Err(DeviceError::Forbidden("the device was revoked".into()))
                }
                _ if denied => return Err(DeviceError::Denied),
                // By id too, only a request that is still open: a pending
                // device always has a code. An expired enrollment that has
                // not asked again has none and may be renewed from the list.
                DeviceState::Pending if device.code_expires.is_none_or(|e| e <= now) => {
                    return Err(DeviceError::CodeExpired)
                }
                DeviceState::Expired if device.code_expires.is_some_and(|e| e <= now) => {
                    return Err(DeviceError::CodeExpired)
                }
                DeviceState::Pending | DeviceState::Expired | DeviceState::Enrolled => {}
            }
            Self::enroll_approved(state, &approving, &id, now, ttl)
        }).await?;
        self.end_sessions(&superseded);
        Ok(approved)
    }

    /// Enrolls `id` on `approver`'s word: ends its one-time code, records
    /// who approved it and replaces older devices of the same machine
    /// (returned).
    fn enroll_approved(
        state: &mut State,
        approver: &DeviceRecord,
        id: &str,
        now: u64,
        ttl: u64,
    ) -> Result<(DeviceRecord, Vec<String>), DeviceError> {
        let device = state.devices.get_mut(id).ok_or(DeviceError::NotFound)?;
        device.enrolled_at = Some(now);
        device.enrolled_until = Some(now + ttl);
        device.enrolled_by = Some(approver.id.clone());
        device.strong = approver.strong;
        device.code_sha256 = None;
        device.code_expires = None;
        let approved = device.clone();
        Self::push_audit(
            state,
            &approver.account,
            AuditEvent::at("device_enrolled", now)
                .device(Some(id))
                .subject(approver.id.clone()),
        );
        let superseded = Self::supersede(
            state,
            &approver.account,
            id,
            approved.machine.as_deref(),
            now,
        );
        Ok((approved, superseded))
    }

    /// `account`'s device waiting with `code`. Changes nothing: the code
    /// still works afterwards.
    pub fn waiting_request(
        &self,
        account: &str,
        code: &str,
    ) -> Result<WaitingRequest, DeviceError> {
        let now = self.now();
        let state = self.state.lock().expect("devices");
        let device = state.waiting(account, code, now)?;
        let expires_at = device.code_expires.unwrap_or(now);
        Ok(WaitingRequest {
            device: device.clone(),
            requested_at: expires_at.saturating_sub(CODE_TTL_SECS),
            expires_at,
            requested_ip: state
                .requests
                .get(&device.id)
                .and_then(|r| r.requested_ip.clone()),
        })
    }

    /// `account`'s enrolled computers: what a phone of the account reaches.
    /// A web browser (platform `web`) is enrolled too but shares no machine.
    pub fn computers(&self, account: &str) -> Vec<DeviceRecord> {
        let now = self.now();
        let mut devices = self.list(account);
        devices.retain(|d| {
            !d.is_phone() && d.platform != "web" && d.state(now) == DeviceState::Enrolled
        });
        devices
    }

    /// `approver` (an enrolled device of `account`) approves or denies the
    /// request of device `target`, which must be the one showing `code`.
    /// Checked and changed under one lock, and the code is gone after either
    /// answer, so a request is decided once. `via` says where the decision
    /// came from, for the audit log. The caller has checked for a recent
    /// sign-in.
    pub async fn decide(
        &self,
        account: &str,
        approver: &str,
        target: &str,
        code: &str,
        decision: Decision,
        via: &str,
    ) -> Result<DeviceRecord, DeviceError> {
        if approver == target {
            return Err(DeviceError::SelfApproval);
        }
        let now = self.now();
        let ttl = self.policy.ttl_secs;
        let (decided, superseded) = self
            .mutate(|state| {
                let approving = state
                    .devices
                    .get(approver)
                    .filter(|d| d.account == account && d.state(now) == DeviceState::Enrolled)
                    .cloned()
                    .ok_or_else(|| {
                        DeviceError::Forbidden("decide from an enrolled device".into())
                    })?;
                let device = state.waiting(account, code, now)?;
                if device.id != target {
                    return Err(DeviceError::RequestNotFound);
                }
                let kind = match decision {
                    Decision::Approve => {
                        if approving.is_phone() && !device.is_phone() {
                            return Err(DeviceError::Forbidden(PHONE_APPROVES_COMPUTER.into()));
                        }
                        "device_approved"
                    }
                    Decision::Deny => "device_denied",
                };
                Self::push_audit(
                    state,
                    account,
                    AuditEvent::at(kind, now)
                        .device(Some(approver))
                        .subject(target)
                        .detail(via),
                );
                if decision == Decision::Approve {
                    return Self::enroll_approved(state, &approving, target, now, ttl);
                }
                let device = state.devices.get_mut(target).ok_or(DeviceError::NotFound)?;
                device.code_sha256 = None;
                device.code_expires = None;
                let denied = device.clone();
                state.requests.insert(
                    target.to_owned(),
                    PairingRequest {
                        requested_ip: None,
                        denied_at: Some(now),
                    },
                );
                Ok((denied, Vec::new()))
            })
            .await?;
        self.end_sessions(&superseded);
        Ok(decided)
    }

    /// Whether device `id`'s last pairing request was denied.
    pub fn is_denied(&self, id: &str) -> bool {
        self.state.lock().expect("devices").denied(id)
    }

    /// Opens a device session: `sig` over [`session_message`] with the
    /// device key. Returns the session token and its expiry.
    ///
    /// The session renews an enrolled device's enrollment (sliding): its
    /// end moves to `ttl` from now, recorded when that moves it by more
    /// than [`RENEW_STEP_SECS`] (at most half the TTL), so a device in use
    /// does not expire. An expired, pending or revoked device gets no
    /// session and is not renewed.
    pub async fn open_session(
        &self,
        account: &str,
        device: &str,
        ts: u64,
        sig: &str,
    ) -> Result<(String, u64), DeviceError> {
        let now = self.now();
        let record = self
            .get(device)
            .filter(|d| d.account == account)
            .ok_or(DeviceError::NotFound)?;
        let raw = decode_public_key(&record.public_key).map_err(DeviceError::Invalid)?;
        let proof = self.check_proof(&raw, &session_message(device, ts), ts, sig)?;
        let until = match record.state(now) {
            DeviceState::Pending | DeviceState::Expired if self.is_denied(device) => {
                return Err(DeviceError::Denied)
            }
            DeviceState::Enrolled => record.enrolled_until.unwrap_or(now),
            DeviceState::Pending => {
                return Err(if self.policy.strict_for(record.is_phone()) {
                    DeviceError::Forbidden(
                        "this device is waiting for approval from an enrolled device".into(),
                    )
                } else {
                    DeviceError::ReauthRequired(
                        "this device is not enrolled yet: sign in again (`cua auth login`) to enroll it, or approve it from an enrolled device".into(),
                    )
                })
            }
            DeviceState::Expired => {
                return Err(if self.policy.strict_for(record.is_phone()) {
                    DeviceError::Forbidden(
                        "this device needs re-verification: approve it from an enrolled device"
                            .into(),
                    )
                } else {
                    DeviceError::ReauthRequired(
                        "this device's enrollment expired after a period without use: sign in again (`cua auth login`) to re-verify it, or approve it from an enrolled device".into(),
                    )
                })
            }
            DeviceState::Revoked => {
                return Err(DeviceError::Revoked("this device was revoked".into()))
            }
        };
        self.use_proof(account, proof)?;
        let ttl = self.policy.ttl_secs;
        let step = RENEW_STEP_SECS.min(ttl / 2);
        // The common case moves nothing that must survive a restart: the
        // device was renewed within the last step, so only its last-seen
        // time changes, in memory (written with the next real change).
        // Rewriting and fsyncing the whole devices file on every session
        // held the devices lock for the write, and a reconnecting fleet
        // opens several sessions a second (CUA-2323).
        let kept = {
            let mut state = self.state.lock().expect("devices");
            match state.devices.get_mut(device) {
                Some(d) if d.state(now) == DeviceState::Enrolled => {
                    let current = d.enrolled_until.unwrap_or(now);
                    (now + ttl <= current.saturating_add(step)).then(|| {
                        d.last_seen = Some(now);
                        current
                    })
                }
                // Revoked or expired since the read above: `mutate` below
                // leaves it as it is.
                _ => None,
            }
        };
        let until = if let Some(current) = kept {
            // One audit line per device per interval, like other access.
            self.audit_throttled(
                &format!("session:{device}"),
                account,
                AuditEvent::at("device_session", now).device(Some(device)),
            );
            current
        } else {
            self.mutate(|state| {
                let mut until = until;
                if let Some(d) = state.devices.get_mut(device) {
                    d.last_seen = Some(now);
                    // Re-checked under the lock: revoked or expired since
                    // the read above stays as it is.
                    if d.state(now) == DeviceState::Enrolled {
                        let current = d.enrolled_until.unwrap_or(now);
                        let renewed = now + ttl;
                        if renewed > current.saturating_add(step) {
                            d.enrolled_until = Some(renewed);
                        }
                        until = d.enrolled_until.unwrap_or(until);
                    }
                }
                Self::push_audit(
                    state,
                    account,
                    AuditEvent::at("device_session", now).device(Some(device)),
                );
                Ok(until)
            })
            .await
            .unwrap_or(until)
        };
        let expires = (now + self.policy.session_ttl_secs).min(until);
        let token = new_session_token();
        let mut guard = self.sessions.lock().expect("sessions");
        let (sessions, log) = &mut *guard;
        sessions.retain(|_, s| s.expires > now);
        let session = Session {
            account: account.to_owned(),
            device: device.to_owned(),
            expires,
        };
        let hash = sha256_hex(&token);
        sessions.insert(hash.clone(), session.clone());
        let mut lines = vec![SessionLine::Open {
            open: hash,
            session,
        }];
        lines.extend(
            bound_sessions(sessions, Some(account), MAX_SESSIONS, MAX_SESSION_BYTES)
                .into_iter()
                .map(|end| SessionLine::End { end }),
        );
        self.journal_sessions(sessions, log, &lines);
        Ok((token, expires))
    }

    /// Whether device `id` is enrolled right now (not pending, expired or
    /// revoked).
    pub fn is_enrolled(&self, id: &str) -> bool {
        self.get(id)
            .is_some_and(|d| d.state(self.now()) == DeviceState::Enrolled)
    }

    /// Whether device `id` is a phone ([`DeviceRecord::phone`]).
    pub fn is_phone(&self, id: &str) -> bool {
        self.get(id).is_some_and(|d| d.is_phone())
    }

    /// The enrolled device behind session `token` for `account`, if the
    /// session is live and the device still enrolled.
    pub fn session_device(&self, account: &str, token: &str) -> Option<String> {
        let now = self.now();
        let session = self
            .sessions
            .lock()
            .expect("sessions")
            .0
            .get(&sha256_hex(token))
            .cloned()?;
        if session.account != account || session.expires <= now {
            return None;
        }
        self.get(&session.device)
            .filter(|d| d.state(now) == DeviceState::Enrolled)
            .map(|d| d.id)
    }

    /// Renames `id`.
    pub async fn rename(
        &self,
        account: &str,
        actor: &str,
        id: &str,
        name: &str,
    ) -> Result<DeviceRecord, DeviceError> {
        let name = clean_name(name);
        if name.is_empty() {
            return Err(DeviceError::Invalid("empty name".into()));
        }
        let now = self.now();
        self.mutate(|state| {
            let device = state
                .devices
                .get_mut(id)
                .filter(|d| d.account == account)
                .ok_or(DeviceError::NotFound)?;
            device.name = name.clone();
            let renamed = device.clone();
            Self::push_audit(
                state,
                account,
                AuditEvent::at("device_renamed", now)
                    .device(Some(actor))
                    .subject(id)
                    .detail(name),
            );
            Ok(renamed)
        })
        .await
    }

    /// Records on disk that the erasure of `account` began, with every address
    /// it is known by: `emails` and those an earlier call that did not finish
    /// recorded. Returns them all. Nothing of the account may be erased before
    /// this succeeded: the stores are where the addresses come from, and a
    /// call after a crash gets them from here. [`Self::end_erase`] forgets
    /// them.
    pub async fn begin_erase(
        &self,
        account: &str,
        emails: &[String],
    ) -> std::io::Result<Vec<String>> {
        let (known, written) = self.archives.inner.begin(account, emails)?;
        written.await?;
        Ok(known)
    }

    /// Forgets what [`Self::begin_erase`] recorded, once nothing names
    /// `account` any more. The erasure is complete when this succeeded.
    pub async fn end_erase(&self, account: &str) -> std::io::Result<()> {
        self.archives.inner.end(account).await?;
        Ok(())
    }

    /// Erases everything this store holds for `account` (account deletion):
    /// its device records are deleted (not revoked), its sessions ended and
    /// the session journal rewritten without them, its whole audit chain
    /// dropped (other accounts' chains are separate and still verify) and
    /// its access-throttle entries forgotten. Oversized audit files that were
    /// set aside are only queued to be searched, which is on disk before
    /// anything is erased: ask [`Self::archives_erased`] for the outcome.
    /// Idempotent; every file is rewritten each call so a retry after a failed
    /// write finishes the job.
    pub async fn erase_account(
        &self,
        account: &str,
        emails: &[String],
    ) -> Result<DeviceErase, DeviceError> {
        // Only queued: the files can be huge, and what follows this (grants,
        // pairing codes, the pool) must not wait for them.
        let queued = {
            let inner = self.archives.inner.clone();
            let (account, emails) = (account.to_owned(), emails.to_vec());
            tokio::task::spawn_blocking(move || inner.request(&account, &emails))
                .await
                .map_err(|e| DeviceError::Storage(e.to_string()))?
        };
        queued
            .await
            .map_err(|e| DeviceError::Storage(e.to_string()))?;
        self.archives.inner.resume();
        let mut out = DeviceErase::default();
        // Then the devices, persisted before they leave memory.
        let mut ids: Vec<String> = Vec::new();
        {
            let mut gone = Vec::new();
            self.mutate(|state| {
                gone = state
                    .devices
                    .values()
                    .filter(|d| d.account == account)
                    .map(|d| d.id.clone())
                    .collect();
                for id in &gone {
                    state.devices.remove(id);
                }
                Ok(())
            })
            .await?;
            ids.extend(gone);
        }
        out.devices = ids.len();
        // Sessions of those devices (and any other of the account's).
        let sessions_written = {
            let mut guard = self.sessions.lock().expect("sessions");
            let (sessions, log) = &mut *guard;
            let before = sessions.len();
            sessions.retain(|_, s| s.account != account && !ids.contains(&s.device));
            out.sessions = before - sessions.len();
            // Rewrite the journal: its old `open` lines carry the account.
            if log.path.is_some() {
                self.sessions_file.replace(log.snapshot(sessions))
            } else {
                Durable::ready()
            }
        };
        sessions_written
            .await
            .map_err(|e| DeviceError::Storage(e.to_string()))?;
        // Used proofs are kept by hashes only and expire in minutes; the
        // access throttle's keys name the account.
        self.throttle
            .lock()
            .expect("throttle")
            .retain(|k, _| !k.contains(account));
        // The account's own audit chain.
        let audit_written = {
            let mut audit = self.audit.lock().expect("audit");
            if let Some(log) = audit.logs.remove(account) {
                out.audit_entries = log.len();
            }
            // Other accounts' entries that name this one are rewritten and
            // their chains re-chained from the first changed entry.
            let key = self.audit_key;
            for log in audit.logs.values_mut() {
                out.audit_rewritten += rewrite_audit(log, account, emails, &key);
            }
            audit.recount();
            if audit.path.is_some() {
                self.audit_file.replace(audit.snapshot())
            } else {
                Durable::ready()
            }
        };
        audit_written
            .await
            .map_err(|e| DeviceError::Storage(e.to_string()))?;
        Ok(out)
    }

    /// Whether the audit files set aside as oversized no longer name
    /// `account` or `emails` (true when there are none). An
    /// [`Self::erase_account`] starts that and does not wait for it: until
    /// this is true the account is not erased completely. It goes on over
    /// restarts.
    pub async fn archives_erased(&self, account: &str, emails: &[String]) -> std::io::Result<bool> {
        let inner = self.archives.inner.clone();
        let (account, emails) = (account.to_owned(), emails.to_vec());
        tokio::task::spawn_blocking(move || inner.is_erased(&account, &emails))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Revokes `id` and ends its sessions.
    pub async fn revoke(
        &self,
        account: &str,
        actor: &str,
        id: &str,
        step_up: bool,
    ) -> Result<DeviceRecord, DeviceError> {
        let now = self.now();
        let revoked = self.mutate(|state| {
            // A phone may take itself off the account; taking another device
            // off needs a sign-in made just now.
            if actor != id && !step_up && state.devices.get(actor).is_some_and(|d| d.is_phone()) {
                return Err(DeviceError::ReauthRequired(
                    "removing another phone or computer from a phone needs you to sign in again just now".into(),
                ));
            }
            let device = state
                .devices
                .get_mut(id)
                .filter(|d| d.account == account)
                .ok_or(DeviceError::NotFound)?;
            if device.revoked_at.is_none() {
                device.revoked_at = Some(now);
            }
            device.code_sha256 = None;
            device.code_expires = None;
            let revoked = device.clone();
            Self::push_audit(
                state,
                account,
                AuditEvent::at("device_revoked", now)
                    .device(Some(actor))
                    .subject(id),
            );
            Ok(revoked)
        }).await?;
        self.end_sessions(&[id.to_owned()]);
        Ok(revoked)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::signature::KeyPair as _;
    use serde_json::json;

    /// A device key for tests.
    pub(crate) struct TestKey {
        pair: ring::signature::EcdsaKeyPair,
    }

    impl TestKey {
        pub(crate) fn new() -> Self {
            let rng = ring::rand::SystemRandom::new();
            let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
            let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
            Self {
                pair: ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap(),
            }
        }

        pub(crate) fn public(&self) -> String {
            b64().encode(self.pair.public_key().as_ref())
        }

        pub(crate) fn id(&self) -> String {
            device_id(self.pair.public_key().as_ref())
        }

        pub(crate) fn sign(&self, message: &str) -> String {
            let rng = ring::rand::SystemRandom::new();
            b64().encode(self.pair.sign(&rng, message.as_bytes()).unwrap().as_ref())
        }
    }

    /// Registers `key` with an unverified email (the rules before a
    /// verified email let a fresh sign-in enroll further devices).
    async fn register(
        store: &DeviceStore,
        account: &str,
        key: &TestKey,
        bootstrap: bool,
        auth_time: Option<u64>,
    ) -> Result<Registered, DeviceError> {
        register_on(
            store, account, key, bootstrap, auth_time, false, None, false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_on(
        store: &DeviceStore,
        account: &str,
        key: &TestKey,
        bootstrap: bool,
        auth_time: Option<u64>,
        email_verified: bool,
        machine_id: Option<&str>,
        mfa: bool,
    ) -> Result<Registered, DeviceError> {
        let ts = store.now();
        let public = key.public();
        let sig = key.sign(&register_message(&key.id(), ts));
        store
            .register(&Registration {
                account,
                user: account,
                public_key: &public,
                name: "laptop",
                platform: "macos",
                machine_id,
                ts,
                sig: &sig,
                bootstrap,
                auth_time,
                email_verified,
                mfa,
                phone: false,
                capabilities: None,
                client_ip: None,
            })
            .await
    }

    async fn session(
        store: &DeviceStore,
        account: &str,
        key: &TestKey,
    ) -> Result<String, DeviceError> {
        let ts = store.now();
        store
            .open_session(
                account,
                &key.id(),
                ts,
                &key.sign(&session_message(&key.id(), ts)),
            )
            .await
            .map(|(t, _)| t)
    }

    fn enforcing() -> DevicePolicy {
        DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        }
    }

    #[tokio::test]
    async fn asking_to_bootstrap_does_not_lift_the_cap_on_waiting_devices() {
        let store = DeviceStore::in_memory_at(enforcing(), 1_800_000_000);
        // A refreshed token: its sign-in is long past the bootstrap window.
        let stale = Some(store.now() - 86_400);
        let mut keys = Vec::new();
        for _ in 0..MAX_WAITING_PER_ACCOUNT {
            let key = TestKey::new();
            let r = register(&store, "acct", &key, true, stale).await.unwrap();
            assert!(r.code.is_some(), "waits for an approval");
            keys.push(key);
        }
        let refused = register(&store, "acct", &TestKey::new(), true, stale).await;
        assert!(
            matches!(&refused, Err(DeviceError::Forbidden(m)) if m.contains("already waiting")),
            "{refused:?}"
        );
        // One that waits already may ask for a new code.
        store.advance_now(1);
        register(&store, "acct", &keys[0], true, stale)
            .await
            .unwrap();

        // Keys whose codes ran out do not come back past the cap either.
        store.advance_now(CODE_TTL_SECS + 1);
        for _ in 0..MAX_WAITING_PER_ACCOUNT {
            register(&store, "acct", &TestKey::new(), true, stale)
                .await
                .unwrap();
        }
        assert!(register(&store, "acct", &keys[0], true, stale)
            .await
            .is_err());

        // The owner, signed in just now, still enrolls.
        let r = register(&store, "acct", &TestKey::new(), true, Some(store.now()))
            .await
            .unwrap();
        assert!(r.code.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_audit_key_is_an_error_and_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let key_path = dir.path().join("devices.json.audit-key");
        drop(DeviceStore::open(path.clone(), enforcing()).unwrap());
        let key = std::fs::read(&key_path).unwrap();
        let mode = |m| std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        if std::fs::read(&key_path).is_ok() {
            return; // Root reads any file.
        }
        let opened = DeviceStore::open(path, enforcing());
        mode(0o600).unwrap();
        assert!(opened.is_err(), "opened with another audit key");
        assert_eq!(std::fs::read(&key_path).unwrap(), key);
    }

    /// A device enrolled as an iPhone before phones were a class carries no
    /// mark. It is a phone all the same: by its platform at once, and marked
    /// (and written back) when the store is opened.
    #[tokio::test]
    async fn a_device_enrolled_as_an_iphone_before_the_mark_is_a_phone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let key = TestKey::new();
        let ts = now_secs();
        let public = key.public();
        let sig = key.sign(&register_message(&key.id(), ts));
        store
            .register(&Registration {
                account: "acct",
                user: "acct",
                public_key: &public,
                name: "Dillon's iPhone",
                platform: "ios",
                machine_id: None,
                ts,
                sig: &sig,
                bootstrap: true,
                auth_time: Some(now_secs()),
                email_verified: false,
                mfa: false,
                // The old relay did not mark it.
                phone: false,
                capabilities: None,
                client_ip: None,
            })
            .await
            .unwrap();
        assert!(!store.get(&key.id()).unwrap().phone, "no mark was written");
        assert!(store.get(&key.id()).unwrap().is_phone());
        assert!(store.is_phone(&key.id()), "a phone by its platform");
        // Opened again, it carries the mark, and the file does too.
        let reopened = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert!(reopened.get(&key.id()).unwrap().phone);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"phone\":true"), "{raw}");
        // A computer is not made one.
        let laptop = TestKey::new();
        register(&reopened, "acct", &laptop, true, Some(now_secs()))
            .await
            .unwrap();
        assert!(!reopened.is_phone(&laptop.id()));
    }

    /// A policy with a grace period running (the safe default is ended; a
    /// few tests exercise the rollout exception explicitly).
    fn with_grace() -> DevicePolicy {
        DevicePolicy {
            grace_secs: 14 * 86_400,
            ..DevicePolicy::default()
        }
    }

    #[tokio::test]
    async fn first_device_bootstraps_only_with_a_fresh_sign_in_after_the_grace_period() {
        let store = DeviceStore::in_memory(enforcing());
        let first = TestKey::new();
        // A stale sign-in (a long-lived session) is not enough.
        let stale = register(&store, "acct", &first, true, Some(now_secs() - 3600))
            .await
            .unwrap();
        assert_eq!(stale.device.state(now_secs()), DeviceState::Pending);
        assert!(stale.code.is_some());
        assert!(session(&store, "acct", &first).await.is_err());
        // No auth_time claim at all: not enough either.
        let first_again = register(&store, "acct", &first, true, None).await.unwrap();
        assert!(first_again.code.is_some());
        let fresh = register(&store, "acct", &first, true, Some(now_secs() - 5))
            .await
            .unwrap();
        assert_eq!(fresh.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(
            fresh.device.enrolled_by.as_deref(),
            Some("bootstrap:fresh-sign-in")
        );
        let token = session(&store, "acct", &first).await.unwrap();
        assert_eq!(
            store.session_device("acct", &token).as_deref(),
            Some(first.id().as_str())
        );
        // The session is bound to its account.
        assert!(store.session_device("other", &token).is_none());

        // On a long-lived session a second device cannot bootstrap.
        let second = TestKey::new();
        let pending = register(&store, "acct", &second, true, Some(now_secs() - 3600))
            .await
            .unwrap();
        assert_eq!(pending.device.state(now_secs()), DeviceState::Pending);
        let code = pending.code.unwrap();
        // ...until an enrolled device confirms its code.
        assert!(matches!(
            store
                .approve("acct", &second.id(), Some(&code), None, true)
                .await,
            Err(DeviceError::Forbidden(_))
        ));
        assert!(matches!(
            store
                .approve("other", &first.id(), Some(&code), None, true)
                .await,
            Err(DeviceError::Forbidden(_))
        ));
        let approved = store
            .approve(
                "acct",
                &first.id(),
                Some(&code.to_lowercase().replace('-', "")),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(approved.enrolled_by.as_deref(), Some(first.id().as_str()));
        assert!(session(&store, "acct", &second).await.is_ok());
        // The code is single use.
        assert!(store
            .approve("acct", &first.id(), Some(&code), None, true)
            .await
            .is_err());

        let kinds: Vec<_> = store
            .audit_log("acct", 100)
            .into_iter()
            .map(|e| e.kind.clone())
            .collect();
        assert!(kinds.contains(&"device_registered".to_string()));
        assert!(kinds.contains(&"device_enrolled".to_string()));
        assert!(kinds.contains(&"device_session".to_string()));
        assert!(store.audit_log("other", 100).is_empty());
    }

    #[tokio::test]
    async fn grace_period_lets_the_first_device_bootstrap_without_a_fresh_sign_in() {
        let store = DeviceStore::in_memory(with_grace());
        assert!(store.in_grace(now_secs()));
        let key = TestKey::new();
        let r = register(&store, "acct", &key, true, None).await.unwrap();
        assert_eq!(r.device.enrolled_by.as_deref(), Some("bootstrap:grace"));
        // The platform the device reported is kept (cleaned).
        assert_eq!(r.device.platform, "macos");
        assert_eq!(clean_platform(" Windows "), "windows");
        assert_eq!(clean_platform("mac os; drop"), "");
        // Only the first one.
        let other = TestKey::new();
        assert!(register(&store, "acct", &other, true, None)
            .await
            .unwrap()
            .code
            .is_some());
    }

    #[tokio::test]
    async fn a_fresh_sign_in_recovers_from_devices_enrolled_on_the_grace_periods_word() {
        // During the grace period someone with a stolen session enrolls
        // first. (Strict policy: by default a fresh sign-in enrolls any
        // device, so the last step below is strict-only.)
        let store = DeviceStore::in_memory(DevicePolicy {
            require_approval: true,
            ..with_grace()
        });
        let thief = TestKey::new();
        let r = register(&store, "acct", &thief, true, None).await.unwrap();
        assert_eq!(r.device.enrolled_by.as_deref(), Some("bootstrap:grace"));
        assert!(!r.device.strong);
        // Devices it approves are not strong either.
        let accomplice = TestKey::new();
        let code = register(&store, "acct", &accomplice, false, None)
            .await
            .unwrap()
            .code
            .unwrap();
        assert!(
            !store
                .approve("acct", &thief.id(), Some(&code), None, true)
                .await
                .unwrap()
                .strong
        );
        // The owner signs in freshly and still bootstraps, then revokes them.
        let owner = TestKey::new();
        let r = register(&store, "acct", &owner, true, Some(now_secs()))
            .await
            .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        assert!(r.device.strong);
        store
            .revoke("acct", &owner.id(), &thief.id(), true)
            .await
            .unwrap();
        store
            .revoke("acct", &owner.id(), &accomplice.id(), true)
            .await
            .unwrap();
        // Now a strong device exists: a fresh sign-in alone no longer
        // enrolls another one.
        let next = TestKey::new();
        assert!(register(&store, "acct", &next, true, Some(now_secs()))
            .await
            .unwrap()
            .code
            .is_some());
    }

    #[tokio::test]
    async fn a_malleated_signature_is_still_a_replay() {
        let store = DeviceStore::in_memory(enforcing());
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        let ts = now_secs();
        let sig = key.sign(&session_message(&key.id(), ts));
        store
            .open_session("acct", &key.id(), ts, &sig)
            .await
            .unwrap();
        // (r, n - s) verifies too.
        let raw = b64().decode(&sig).unwrap();
        const N: [u8; 32] = [
            0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2,
            0xfc, 0x63, 0x25, 0x51,
        ];
        let s = &raw[32..];
        let mut twin = [0u8; 32];
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let v = N[i] as i16 - s[i] as i16 - borrow;
            borrow = i16::from(v < 0);
            twin[i] = v.rem_euclid(256) as u8;
        }
        let mut malleated = raw[..32].to_vec();
        malleated.extend_from_slice(&twin);
        let malleated = b64().encode(malleated);
        assert!(verify(
            &decode_public_key(&key.public()).unwrap(),
            &session_message(&key.id(), ts),
            &malleated
        ));
        assert!(matches!(
            store.open_session("acct", &key.id(), ts, &malleated).await,
            Err(DeviceError::Proof(_))
        ));
    }

    #[tokio::test]
    async fn proofs_are_bound_fresh_and_single_use() {
        let store = DeviceStore::in_memory(enforcing());
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        let ts = now_secs();
        let sig = key.sign(&session_message(&key.id(), ts));
        assert!(store
            .open_session("acct", &key.id(), ts, &sig)
            .await
            .is_ok());
        // Replayed.
        assert!(matches!(
            store.open_session("acct", &key.id(), ts, &sig).await,
            Err(DeviceError::Proof(_))
        ));
        // Stale.
        let old = ts - 3600;
        let sig = key.sign(&session_message(&key.id(), old));
        assert!(store
            .open_session("acct", &key.id(), old, &sig)
            .await
            .is_err());
        // Another key's signature.
        let intruder = TestKey::new();
        let sig = intruder.sign(&session_message(&key.id(), ts));
        assert!(store
            .open_session("acct", &key.id(), ts, &sig)
            .await
            .is_err());
        // A key registered to one account cannot join another.
        let ts = now_secs();
        let sig = key.sign(&register_message(&key.id(), ts));
        let public = key.public();
        assert!(matches!(
            store
                .register(&Registration {
                    account: "other",
                    user: "other",
                    public_key: &public,
                    name: "x",
                    ts,
                    sig: &sig,
                    bootstrap: true,
                    auth_time: Some(ts),
                    email_verified: true,
                    ..Registration::default()
                })
                .await,
            Err(DeviceError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn expiry_needs_one_approval_and_revocation_ends_sessions() {
        const START: u64 = 1_800_000_000;
        const TTL: u64 = 10;
        let store = DeviceStore::in_memory_at(
            DevicePolicy {
                grace_secs: 0,
                ttl_secs: TTL,
                ..DevicePolicy::default()
            },
            START,
        );
        let a = TestKey::new();
        let b = TestKey::new();
        register(&store, "acct", &a, true, Some(START))
            .await
            .unwrap();
        let code = register(&store, "acct", &b, false, None)
            .await
            .unwrap()
            .code
            .unwrap();
        store
            .approve("acct", &a.id(), Some(&code), None, true)
            .await
            .unwrap();
        let initial_token = session(&store, "acct", &b).await.unwrap();
        // One second before expiry (`now < until`): still enrolled and session live.
        let before_expiry = store.advance_now(TTL - 1);
        assert_eq!(
            store.get(&a.id()).unwrap().state(before_expiry),
            DeviceState::Enrolled
        );
        assert!(store.is_enrolled(&a.id()));
        assert_eq!(
            store.get(&b.id()).unwrap().state(before_expiry),
            DeviceState::Enrolled
        );
        assert_eq!(
            store.session_device("acct", &initial_token).as_deref(),
            Some(b.id().as_str())
        );
        // Exact boundary (`now == until`): strict `until > now` marks both expired.
        let at_expiry = store.advance_now(1);
        assert_eq!(
            store.get(&a.id()).unwrap().state(at_expiry),
            DeviceState::Expired
        );
        assert!(!store.is_enrolled(&a.id()));
        assert_eq!(
            store.get(&b.id()).unwrap().state(at_expiry),
            DeviceState::Expired
        );
        assert!(store.session_device("acct", &initial_token).is_none());
        assert!(session(&store, "acct", &a).await.is_err());
        assert!(session(&store, "acct", &b).await.is_err());
        // Past expiry (`now > until`): remains expired.
        let after_expiry = store.advance_now(1);
        assert_eq!(
            store.get(&a.id()).unwrap().state(after_expiry),
            DeviceState::Expired
        );
        assert!(session(&store, "acct", &a).await.is_err());
        // With no enrolled device left, a fresh sign-in re-verifies.
        let again = register(&store, "acct", &a, true, Some(after_expiry))
            .await
            .unwrap();
        assert_eq!(again.device.state(after_expiry), DeviceState::Enrolled);
        // b (expired) needs an approval from a; by id this time.
        store
            .approve("acct", &a.id(), None, Some(&b.id()), true)
            .await
            .unwrap();
        let token = session(&store, "acct", &b).await.unwrap();
        assert_eq!(
            store.session_device("acct", &token).as_deref(),
            Some(b.id().as_str())
        );
        store.revoke("acct", &a.id(), &b.id(), true).await.unwrap();
        assert!(store.session_device("acct", &token).is_none());
        assert!(session(&store, "acct", &b).await.is_err());
        assert!(matches!(
            register(&store, "acct", &b, false, None).await,
            Err(DeviceError::Revoked(_))
        ));
    }

    #[tokio::test]
    async fn state_persists_with_the_grace_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        let started = store.enforce_after();
        drop(store);
        let reopened = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(reopened.enforce_after(), started);
        assert_eq!(
            reopened.get(&key.id()).unwrap().state(now_secs()),
            DeviceState::Enrolled
        );
        // Sessions are not persisted: a restart asks devices for a new one.
        assert!(!std::fs::read_to_string(&path).unwrap().contains("cds_"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn the_audit_key_persists_0600_next_to_the_devices_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let key_path = dir.path().join("devices.json.audit-key");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        store.audit("acct", AuditEvent::new("device_registered"));
        assert!(key_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(store);
        // A restart keeps the same key: the chain still verifies (a new
        // random key on every start would break every mac written before).
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert!(reopened.verify_audit_chain("acct").is_ok());
        reopened.audit("acct", AuditEvent::new("device_enrolled"));
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(reopened.audit_log("acct", 10).len(), 2);
    }

    /// Reproduces the relay.cua.ai outage after the S9 hardening deploy
    /// (cua-sdk ae91099e0): the production state volume's `devices.json`
    /// predates the hash-chained audit log, so its `audit` entries are
    /// plain [`AuditEvent`]s with no `seq`/`prev`/`hash`/`mac`. Before this
    /// fix, deserializing them into `Vec<AuditEntry>` failed with "missing
    /// field `seq`", `DeviceStore::open` returned `Err`, `Relay::try_new`
    /// propagated it, and `main` exited non-zero without ever binding the
    /// listener, so `/healthz` never answered, the pod never passed its
    /// readiness probe under the production `securityContext` (non-root,
    /// read-only rootfs), and Traefik had no ready backend ("503 no
    /// available server"), exactly as it did in production. `DeviceStore`
    /// must instead migrate the file in place and start normally.
    #[test]
    fn opening_a_pre_chain_devices_file_migrates_its_audit_log_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        // Byte-for-byte the shape the pre-S9 relay (cua-sdk 4f62b9c91)
        // persists: no `confirmed`-style chain fields on an audit entry.
        let legacy = serde_json::json!({
            "grace_started_at": 1_790_000_000u64,
            "devices": {},
            "audit": {
                "acct": [
                    {
                        "ts": 1_790_000_001u64,
                        "kind": "unenrolled_access",
                        "subject": "ada@example.com"
                    },
                    {
                        "ts": 1_790_000_002u64,
                        "kind": "machine_registered",
                        "machine": "machine-0001",
                        "detail": "test-machine"
                    }
                ]
            }
        });
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        // The bug: this used to be `Err` ("missing field `seq`"), which is
        // exactly what made `Relay::try_new` (and so the whole process)
        // fail at startup on the production volume.
        let store = DeviceStore::open(path.clone(), enforcing())
            .expect("a pre-chain devices file must load, not fail to start");

        // The migrated chain verifies and keeps the original events, in
        // order, now sequenced from 1.
        assert!(store.verify_audit_chain("acct").is_ok());
        let log = store.audit_log("acct", 10);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].seq, 1);
        assert_eq!(log[0].kind, "unenrolled_access");
        assert_eq!(log[1].seq, 2);
        assert_eq!(log[1].kind, "machine_registered");
        assert_eq!(log[1].machine.as_deref(), Some("machine-0001"));

        // The migration is persisted, so a second restart (the pod
        // restarting again) does not re-migrate or duplicate entries, and
        // the chain still verifies under the same (now persisted) key.
        // The log moved out of the devices file into its own.
        let devices: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(devices.get("audit").is_none());
        assert_eq!(devices["grace_started_at"], 1_790_000_000u64);
        let lines = std::fs::read_to_string(AuditLog::path_for(&path)).unwrap();
        assert_eq!(lines.lines().count(), 2);
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(reopened.audit_log("acct", 10).len(), 2);
    }

    #[test]
    fn a_chained_log_in_the_devices_file_moves_out_once_and_keeps_verifying() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let audit_key = load_or_create_audit_key(&path).unwrap();
        let mut log = Vec::new();
        for kind in ["device_registered", "device_enrolled", "device_session"] {
            chain_append(&mut log, AuditEvent::new(kind), &audit_key);
        }
        let mut other = Vec::new();
        chain_append(&mut other, AuditEvent::new("machine_access"), &audit_key);
        // The shape the previous relay persisted: the log inside the file.
        let previous = serde_json::json!({
            "grace_started_at": 1_790_000_000u64,
            "devices": {},
            "audit": { "acct": log, "other": other },
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&previous).unwrap()).unwrap();

        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(store.audit_log("acct", 10), log);
        assert!(store.verify_audit_chain("acct").is_ok());
        assert!(store.verify_audit_chain("other").is_ok());
        // New entries chain on from the moved ones.
        store.audit("acct", AuditEvent::new("machine_access"));
        drop(store);

        let reopened = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let after = reopened.audit_log("acct", 10);
        assert_eq!(after.len(), 4);
        assert_eq!(after[3].seq, 4);
        assert_eq!(after[3].prev, log[2].hash);
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(reopened.audit_log("other", 10).len(), 1);
    }

    #[tokio::test]
    async fn an_audit_event_appends_a_line_and_leaves_the_devices_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        store.flush();
        let devices = std::fs::read(&path).unwrap();
        let log_path = AuditLog::path_for(&path);
        let before = std::fs::read_to_string(&log_path).unwrap();
        let enrollment = before.lines().count();
        assert!(enrollment > 0, "the enrollment is audited");

        for _ in 0..200 {
            store.audit("acct", AuditEvent::new("machine_access"));
        }
        store.flush();
        assert_eq!(std::fs::read(&path).unwrap(), devices);
        let after = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            after.starts_with(&before),
            "earlier lines are never rewritten"
        );
        assert_eq!(after.lines().count(), enrollment + 200);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(
            reopened.audit_log("acct", usize::MAX).len(),
            enrollment + 200
        );
        assert!(reopened.verify_audit_chain("acct").is_ok());
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_the_log_stays_appendable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        store.audit("acct", AuditEvent::new("device_registered"));
        store.audit("acct", AuditEvent::new("device_enrolled"));
        drop(store);
        // A crash mid-append: half a line, no newline.
        let log_path = AuditLog::path_for(&path);
        let mut raw = std::fs::read(&log_path).unwrap();
        raw.extend_from_slice(br#"{"account":"acct","seq":3,"ts":1"#);
        std::fs::write(&log_path, raw).unwrap();

        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(store.audit_log("acct", 10).len(), 2);
        store.audit("acct", AuditEvent::new("device_session"));
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        let log = reopened.audit_log("acct", 10);
        assert_eq!(log.len(), 3);
        assert_eq!(log[2].seq, 3);
        assert!(reopened.verify_audit_chain("acct").is_ok());
    }

    /// Small limits, so a test reaches them: memory keeps 100 entries or
    /// 40 kB, each of the two files 64 kB.
    fn small() -> AuditLimits {
        AuditLimits {
            entries: 100,
            bytes: 40_000,
            segment: 64_000,
        }
    }

    fn open_small(path: &Path) -> DeviceStore {
        DeviceStore::open_limited(path.to_owned(), enforcing(), Arc::default(), small()).unwrap()
    }

    /// Bytes of every audit file next to `path`, those set aside left out.
    fn audit_disk(path: &Path) -> u64 {
        let active = AuditLog::path_for(path);
        [journal::rotated_path(&active), active]
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }

    fn assert_within(store: &DeviceStore, limits: AuditLimits) {
        let audit = store.audit.lock().unwrap();
        assert!(audit.entries <= limits.entries, "{} entries", audit.entries);
        assert!(audit.bytes <= limits.bytes, "{} bytes", audit.bytes);
        let (entries, bytes) = (audit.entries, audit.bytes);
        drop(audit);
        let mut audit = store.audit.lock().unwrap();
        audit.recount();
        assert_eq!((audit.entries, audit.bytes), (entries, bytes), "counted");
    }

    #[test]
    fn the_defaults_bound_disk_to_tens_of_megabytes() {
        let limits = AuditLimits::default();
        assert!(2 * limits.segment <= 64 << 20);
        // One full file holds what memory keeps, and one queued batch fits.
        assert!(limits.bytes < limits.segment);
        assert!(crate::persist::MAX_QUEUED_APPEND_BYTES as u64 <= limits.segment);
    }

    #[test]
    fn a_size_is_never_less_than_the_line_it_stands_for() {
        let key = [1u8; 32];
        let full = AuditEvent::at("machine_\"access\"", u64::MAX)
            .device(Some("dev\\1"))
            .machine("m\n\u{1}")
            .subject("é@example.test")
            .detail("x".repeat(3000))
            .clipped();
        assert_eq!(full.detail.as_ref().unwrap().len(), AUDIT_FIELD_BYTES);
        for event in [AuditEvent::new("k"), full] {
            let mut entry = chain_next(&[], event, &key);
            entry.at_us = u64::MAX;
            let line = serde_json::to_vec(&AuditLineOut {
                account: "a\"b",
                entry: &entry,
            })
            .unwrap();
            assert!((line.len() as u64) < AuditLog::size("a\"b", &entry));
        }
    }

    #[test]
    fn many_accounts_stay_within_the_global_limits_on_disk_and_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = open_small(&path);
        store.audit("quiet", AuditEvent::new("device_registered"));
        for n in 0..1_500 {
            store.audit(
                &format!("acct-{}", n % 70),
                AuditEvent::new("machine_access").detail(format!("n{n}")),
            );
            if n % 100 == 0 {
                store.flush();
                assert!(audit_disk(&path) <= 2 * small().segment);
                assert_within(&store, small());
            }
        }
        store.flush();
        assert!(journal::rotated_path(&AuditLog::path_for(&path)).exists());
        assert!(audit_disk(&path) <= 2 * small().segment);
        // The oldest went first, whosever it was.
        assert!(store.audit_log("quiet", 10).is_empty());
        let newest = store.audit_log(&format!("acct-{}", 1_499 % 70), 10);
        assert_eq!(newest.last().unwrap().detail.as_deref(), Some("n1499"));
        // An account whose entries all left starts a new chain.
        store.audit("quiet", AuditEvent::new("machine_access"));
        drop(store);

        let reopened = open_small(&path);
        assert_within(&reopened, small());
        for n in 0..70 {
            assert!(reopened.verify_audit_chain(&format!("acct-{n}")).is_ok());
        }
        let log = reopened.audit_log(&format!("acct-{}", 1_499 % 70), 10);
        assert_eq!(log.last(), newest.last());
        assert_eq!(reopened.audit_log("quiet", 10).len(), 1);
    }

    /// Entries of one second go in the order they were recorded, whatever the
    /// accounts are called, also after a restart.
    #[test]
    fn the_newest_entries_stay_when_all_share_a_second() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = open_small(&path);
        let at = now_secs();
        // The account whose name sorts first records last.
        for account in ["zed", "mid", "abe"] {
            for n in 0..45 {
                let mut event = AuditEvent::new("machine_access").detail(format!("n{n}"));
                event.ts = at;
                store.audit(account, event);
            }
        }
        let kept = |store: &DeviceStore| {
            ["abe", "mid", "zed"].map(|a| store.audit_log(a, usize::MAX).len())
        };
        let before = kept(&store);
        assert_eq!(before[0], 45, "the newest: {before:?}");
        assert!(before[1] > before[2], "{before:?}");
        // A snapshot groups the file by account; the order survives it.
        {
            let mut audit = store.audit.lock().unwrap();
            store.audit_file.replace(audit.snapshot()).detach();
        }
        store.flush();
        drop(store);
        let reopened = open_small(&path);
        assert_eq!(kept(&reopened), before);
        for n in 0..50 {
            let mut event = AuditEvent::new("machine_access").detail(format!("n{n}"));
            event.ts = at;
            reopened.audit("abc", event);
        }
        let after = ["abc", "abe", "zed"].map(|a| reopened.audit_log(a, usize::MAX).len());
        assert_eq!((after[0], after[2]), (50, 0), "{after:?}");
        assert!(after[1] > 0);
    }

    #[test]
    fn a_chain_that_began_anew_replaces_its_earlier_part_still_on_disk() {
        let key = [1u8; 32];
        let mut old = Vec::new();
        for _ in 0..3 {
            chain_append(&mut old, AuditEvent::new("machine_access"), &key);
        }
        let mut audit = AuditLog::in_memory();
        for e in old {
            audit.insert("acct", e);
        }
        let new = chain_next(&[], AuditEvent::new("device_session"), &key);
        audit.insert("acct", new.clone());
        assert_eq!(audit.logs["acct"], [new]);
        assert_eq!(audit.entries, 1);
    }

    #[test]
    fn an_account_past_its_limit_is_trimmed_without_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        for _ in 0..(AUDIT_LIMIT + 150) {
            store.audit("acct", AuditEvent::new("machine_access"));
        }
        store.audit("other", AuditEvent::new("machine_access"));
        store.flush();
        assert_eq!(store.audit_log("acct", usize::MAX).len(), AUDIT_LIMIT);
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        let log = reopened.audit_log("acct", usize::MAX);
        assert_eq!(log.len(), AUDIT_LIMIT);
        assert_eq!(log.last().unwrap().seq, (AUDIT_LIMIT + 150) as u64);
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(reopened.audit_log("other", 10).len(), 1);
    }

    /// `n` chained lines of `account`, as earlier relays wrote them.
    fn old_lines(account: &str, n: usize, key: &[u8; 32]) -> Vec<u8> {
        let mut log = Vec::new();
        let mut out = Vec::new();
        for i in 0..n {
            chain_append(
                &mut log,
                AuditEvent::new("machine_access").detail(format!("n{i}")),
                key,
            );
            let entry = log.last().unwrap();
            serde_json::to_writer(&mut out, &AuditLineOut { account, entry }).unwrap();
            out.push(b'\n');
        }
        out
    }

    /// A multi-GiB file from an earlier relay (a hole, then real lines at
    /// its end), under the real limits.
    #[cfg(unix)]
    #[test]
    fn a_huge_old_file_is_moved_aside_unread_and_its_end_stays_in_use() {
        use std::io::{Read as _, Seek as _, Write as _};
        const HUGE: u64 = 3 << 30;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let active = AuditLog::path_for(&path);
        let key = load_or_create_audit_key(&path).unwrap();
        let lines = old_lines("acct", 300, &key);
        let mut f = std::fs::File::create(&active).unwrap();
        f.write_all(b"first").unwrap();
        f.seek(std::io::SeekFrom::Start(HUGE)).unwrap();
        f.write_all(b"\n").unwrap();
        f.write_all(&lines).unwrap();
        drop(f);
        let len = std::fs::metadata(&active).unwrap().len();

        // What a load reads is bounded, on a link so the store sees its own.
        let probe = dir.path().join("probe.jsonl");
        std::fs::hard_link(&active, &probe).unwrap();
        let (log, loaded) = AuditLog::load(probe, AuditLimits::default()).unwrap();
        assert!(loaded.bytes <= AUDIT_TOTAL_BYTES + 1, "{loaded:?}");
        assert_eq!(log.entries, 300);

        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_within(&store, AuditLimits::default());
        let log = store.audit_log("acct", usize::MAX);
        assert_eq!(log.len(), 300);
        assert!(store.verify_audit_chain("acct").is_ok());
        // The journal is small again; the old file is whole, under its new
        // name, and was not copied.
        assert!(audit_disk(&path) < 1 << 20);
        let aside = journal::set_aside_files(&active).unwrap();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::metadata(&aside[0]).unwrap().len(), len);
        let mut head = [0u8; 5];
        let mut f = std::fs::File::open(&aside[0]).unwrap();
        f.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"first");

        // The chain goes on, and a restart reads only the new files.
        store.audit("acct", AuditEvent::new("machine_access"));
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(reopened.audit_log("acct", usize::MAX).len(), 301);
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(journal::set_aside_files(&active).unwrap(), aside);
    }

    #[test]
    fn a_stop_after_moving_the_old_file_aside_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let active = AuditLog::path_for(&path);
        let key = load_or_create_audit_key(&path).unwrap();
        std::fs::write(&active, old_lines("acct", 400, &key)).unwrap();
        // The process dies right after the rename.
        let aside = journal::set_aside_oversized(&active, small().segment)
            .unwrap()
            .expect("moved");
        assert!(!active.exists());

        let store = open_small(&path);
        assert_within(&store, small());
        let log = store.audit_log("acct", usize::MAX);
        assert!(log.len() > 50, "{}", log.len());
        assert_eq!(log.last().unwrap().seq, 400);
        assert!(store.verify_audit_chain("acct").is_ok());
        assert_eq!(journal::set_aside_files(&active).unwrap(), [aside]);
        assert!(active.exists(), "its window is the new journal");
    }

    #[tokio::test]
    async fn an_erasure_reaches_the_rotated_file_and_the_one_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let active = AuditLog::path_for(&path);
        let key = load_or_create_audit_key(&path).unwrap();
        let mut old = old_lines("ada-sub", 200, &key);
        let bob = old_lines("bob-sub", 200, &key);
        old.extend(&bob);
        let named = chain_next(
            &[],
            AuditEvent::new("shared_access")
                .subject("Ada@Example.test")
                .detail("by ada-sub"),
            &key,
        );
        serde_json::to_writer(
            &mut old,
            &AuditLineOut {
                account: "cy-sub",
                entry: &named,
            },
        )
        .unwrap();
        old.push(b'\n');
        std::fs::write(&active, &old).unwrap();

        let store = open_small(&path);
        for _ in 0..200 {
            store.audit("ada-sub", AuditEvent::new("machine_access"));
        }
        store.flush();
        assert!(journal::rotated_path(&active).exists());
        let emails = vec!["ada@example.test".to_owned()];
        let erased = store.erase_account("ada-sub", &emails).await.unwrap();
        assert!(erased.audit_entries > 0);
        archives_done(&store, "ada-sub", &emails);
        for e in std::fs::read_dir(dir.path()).unwrap() {
            let raw = std::fs::read(e.unwrap().path()).unwrap();
            let raw = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            assert!(!raw.contains("ada-sub") && !raw.contains("ada@example"));
        }
        // The file set aside keeps its size and everyone else's lines.
        let aside = journal::set_aside_files(&active).unwrap();
        let kept = std::fs::read(&aside[0]).unwrap();
        assert_eq!(kept.len(), old.len());
        assert!(kept.windows(bob.len()).any(|w| w == bob));
        let blank = |l: &&[u8]| !l.is_empty() && l.iter().all(|b| *b == b' ');
        let blanked = kept.split(|b| *b == b'\n').filter(blank).count();
        assert_eq!(blanked, 200, "every line of the account");
        let last = kept.split(|b| *b == b'\n').rev().nth(1).unwrap();
        let last: AuditLineIn = serde_json::from_slice(last).unwrap();
        assert_eq!(last.account, "cy-sub");
        assert!(last.entry.event.subject.is_some());
        // Again: nothing left to do, and nothing comes back.
        let again = store.erase_account("ada-sub", &emails).await.unwrap();
        assert_eq!(again, DeviceErase::default());
        drop(store);
        let reopened = open_small(&path);
        assert!(reopened.audit_log("ada-sub", 10).is_empty());
    }

    /// Waits until `account` is out of the audit files set aside.
    fn archives_done(store: &DeviceStore, account: &str, emails: &[String]) {
        let start = std::time::Instant::now();
        while !store.archives.inner.is_erased(account, emails).unwrap() {
            assert!(start.elapsed().as_secs() < 30, "still not erased");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        store.flush();
    }

    /// A devices file with an oversized audit log of two accounts next to it.
    fn with_old_log(dir: &Path) -> (PathBuf, PathBuf) {
        let path = dir.join("devices.json");
        let active = AuditLog::path_for(&path);
        let key = load_or_create_audit_key(&path).unwrap();
        let mut old = old_lines("ada-sub", 200, &key);
        old.extend(old_lines("bob-sub", 200, &key));
        std::fs::write(&active, old).unwrap();
        (path, active)
    }

    #[tokio::test]
    async fn an_erasure_does_not_wait_for_the_file_set_aside_or_call_it_done() {
        let dir = tempfile::tempdir().unwrap();
        let (path, active) = with_old_log(dir.path());
        let store = open_small(&path);
        let aside = journal::set_aside_files(&active).unwrap();
        let read = || String::from_utf8(std::fs::read(&aside[0]).unwrap()).unwrap();
        let paused = &store.archives.inner.paused;
        paused.store(true, std::sync::atomic::Ordering::Relaxed);
        // Both return while the file is not even opened, and neither is
        // said to be done.
        for account in ["ada-sub", "bob-sub"] {
            store.erase_account(account, &[]).await.unwrap();
            assert!(store.audit_log(account, 10).is_empty());
        }
        for account in ["ada-sub", "bob-sub"] {
            assert!(!store.archives_erased(account, &[]).await.unwrap());
            assert!(read().contains(account));
        }
        paused.store(false, std::sync::atomic::Ordering::Relaxed);
        archives_done(&store, "ada-sub", &[]);
        archives_done(&store, "bob-sub", &[]);
        assert!(!read().contains("ada-sub") && !read().contains("bob-sub"));
        // Asked again, it is known; with another address, it is not.
        store.erase_account("ada-sub", &[]).await.unwrap();
        assert!(store.archives_erased("ada-sub", &[]).await.unwrap());
        let email = ["ada@example.test".to_owned()];
        assert!(!store.archives_erased("ada-sub", &email).await.unwrap());
        store.erase_account("ada-sub", &email).await.unwrap();
        archives_done(&store, "ada-sub", &email);
        // A later one with another address again forgets neither.
        let other = ["ada@other.test".to_owned()];
        store.erase_account("ada-sub", &other).await.unwrap();
        archives_done(&store, "ada-sub", &other);
        assert!(store.archives_erased("ada-sub", &email).await.unwrap());
    }

    #[tokio::test]
    async fn an_erasure_that_cannot_be_saved_as_done_is_not_called_done() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = with_old_log(dir.path());
        let store = open_small(&path);
        let paused = &store.archives.inner.paused;
        paused.store(true, std::sync::atomic::Ordering::Relaxed);
        store.erase_account("ada-sub", &[]).await.unwrap();
        // A directory in the file's place: nothing more can be saved there.
        let saved = dir.path().join("devices.json.audit-erasures.json");
        std::fs::remove_file(&saved).unwrap();
        std::fs::create_dir(&saved).unwrap();
        paused.store(false, std::sync::atomic::Ordering::Relaxed);
        let start = std::time::Instant::now();
        while store.archives.inner.is_running() {
            assert!(start.elapsed().as_secs() < 30, "still running");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!store.archives_erased("ada-sub", &[]).await.unwrap());
        // Still queued: the hourly sweep goes on with it.
        std::fs::remove_dir(&saved).unwrap();
        store.trim_audit(0);
        archives_done(&store, "ada-sub", &[]);
    }

    #[tokio::test]
    async fn an_erasure_that_cannot_be_queued_erases_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = with_old_log(dir.path());
        let store = open_small(&path);
        // The old log's tail holds only the other account's lines.
        store.audit("ada-sub", AuditEvent::new("machine_access"));
        let entries = store.audit_log("ada-sub", usize::MAX);
        assert!(!entries.is_empty());
        // A directory in the file's place: nothing can be saved there.
        let saved = dir.path().join("devices.json.audit-erasures.json");
        std::fs::create_dir(&saved).unwrap();
        let emails = ["ada@example.test".to_owned()];
        // Again too: what an earlier call left in memory is not on disk.
        for _ in 0..2 {
            assert!(store.begin_erase("ada-sub", &emails).await.is_err());
            assert!(store.erase_account("ada-sub", &emails).await.is_err());
            assert_eq!(store.audit_log("ada-sub", usize::MAX), entries);
        }

        std::fs::remove_dir(&saved).unwrap();
        store.erase_account("ada-sub", &emails).await.unwrap();
        assert!(store.audit_log("ada-sub", usize::MAX).is_empty());
        archives_done(&store, "ada-sub", &emails);
    }

    #[tokio::test]
    async fn an_erasure_under_way_keeps_its_addresses_over_restarts_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (path, active) = with_old_log(dir.path());
        let saved = dir.path().join("devices.json.audit-erasures.json");
        let raw = || std::fs::read_to_string(&saved).unwrap();
        let emails = vec!["ada@example.test".to_owned()];
        let store = open_small(&path);
        store.audit("ada-sub", AuditEvent::new("machine_access"));
        let known = store.begin_erase("ada-sub", &emails).await.unwrap();
        assert_eq!(known, emails);
        assert!(raw().contains("ada@example.test"));
        drop(store);

        // Nothing was erased yet, and the next call knows no address. That
        // the files set aside are done does not end the erasure.
        let store = open_small(&path);
        assert!(!store.audit_log("ada-sub", 10).is_empty());
        let known = store.begin_erase("ada-sub", &[]).await.unwrap();
        assert_eq!(known, emails);
        store.erase_account("ada-sub", &known).await.unwrap();
        archives_done(&store, "ada-sub", &known);
        drop(store);

        // Nor does it that they are gone.
        for file in journal::set_aside_files(&active).unwrap() {
            std::fs::remove_file(file).unwrap();
        }
        let store = open_small(&path);
        store.trim_audit(0);
        let known = store.begin_erase("ada-sub", &[]).await.unwrap();
        assert_eq!(known, emails);
        store.erase_account("ada-sub", &known).await.unwrap();
        store.end_erase("ada-sub").await.unwrap();
        assert!(!raw().contains("ada"), "{}", raw());
        let known = store.begin_erase("ada-sub", &[]).await.unwrap();
        assert!(known.is_empty());
    }

    #[test]
    fn saved_erasures_that_cannot_be_read_are_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let saved = dir.path().join("devices.json.audit-erasures.json");
        std::fs::write(&saved, b"{\"erasing\":[").unwrap();
        assert!(DeviceStore::open(path, enforcing()).is_err());
        assert_eq!(std::fs::read(&saved).unwrap(), b"{\"erasing\":[");
    }

    #[tokio::test]
    async fn a_restart_goes_on_with_a_queued_erasure_of_the_file_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let (path, active) = with_old_log(dir.path());
        let store = open_small(&path);
        let paused = &store.archives.inner.paused;
        paused.store(true, std::sync::atomic::Ordering::Relaxed);
        store.erase_account("ada-sub", &[]).await.unwrap();
        store.flush();
        drop(store);
        let aside = journal::set_aside_files(&active).unwrap();
        let raw = std::fs::read(&aside[0]).unwrap();
        assert!(String::from_utf8_lossy(&raw).contains("ada-sub"));

        // Nobody asks again: opening is enough.
        let reopened = open_small(&path);
        archives_done(&reopened, "ada-sub", &[]);
        for e in std::fs::read_dir(dir.path()).unwrap() {
            let raw = std::fs::read(e.unwrap().path()).unwrap();
            assert!(!String::from_utf8_lossy(&raw).contains("ada-sub"));
        }
        // Once the operator removed the file nothing is remembered.
        std::fs::remove_file(&aside[0]).unwrap();
        reopened.trim_audit(0);
        assert!(reopened.archives_erased("anyone", &[]).await.unwrap());
    }

    #[test]
    fn a_trim_whose_write_failed_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let active = AuditLog::path_for(&path);
        let store = open_small(&path);
        let mut old = AuditEvent::new("machine_access");
        old.ts = now_secs() - 500 * 86_400;
        store.audit("expired-sub", old);
        store.audit("acct", AuditEvent::new("machine_access"));
        store.flush();
        // A directory in the file's place: the snapshot cannot replace it.
        let saved = dir.path().join("saved");
        std::fs::rename(&active, &saved).unwrap();
        std::fs::create_dir(&active).unwrap();
        assert_eq!(store.trim_audit(400), 1);
        store.flush();
        assert!(!store.audit_file.last_ok());
        std::fs::remove_dir(&active).unwrap();
        std::fs::rename(&saved, &active).unwrap();
        // Nothing new expired, and still the next sweep finishes the job.
        assert_eq!(store.trim_audit(400), 0);
        store.flush();
        let raw = std::fs::read_to_string(&active).unwrap();
        assert!(
            !raw.contains("expired-sub") && raw.contains("acct"),
            "{raw}"
        );
    }

    #[test]
    fn one_account_cannot_use_up_the_proofs_of_the_others() {
        let proof = |n: u64| Proof(sha256(&n.to_be_bytes()));
        let refused = |r: Result<(), DeviceError>| matches!(r, Err(DeviceError::TooManyProofs));
        let mut proofs = Proofs::default();
        // Alone, an account stops at its own limit.
        for n in 0..5 {
            proofs.record("busy", proof(n), 100, 5, 8).unwrap();
        }
        assert!(refused(proofs.record("busy", proof(5), 100, 5, 8)));
        // With the total reached, one over its share is refused, and an
        // account that used few is not.
        for n in 10..13 {
            proofs.record("other", proof(n), 101, 5, 8).unwrap();
        }
        assert_eq!(proofs.used.len(), 8);
        assert!(refused(proofs.record("busy", proof(6), 101, 9, 8)));
        proofs.record("quiet", proof(20), 101, 5, 8).unwrap();
        // No proof is forgotten for it.
        assert!(matches!(
            proofs.record("busy", proof(0), 101, 5, 8),
            Err(DeviceError::Proof(_))
        ));
        // They leave in the order they came, with the accounts' counts.
        let later = 100 + 2 * PROOF_SKEW_SECS + 1;
        proofs.record("busy", proof(30), later, 5, 8).unwrap();
        assert_eq!(proofs.used.len(), 5, "three of other, quiet's, the new one");
        assert_eq!(proofs.expiry.len(), 5);
        proofs.record("busy", proof(31), later * 2, 5, 8).unwrap();
        assert_eq!((proofs.used.len(), proofs.by_account.len()), (1, 1));
    }

    #[tokio::test]
    async fn a_proof_counts_only_once_its_device_is_let_in() {
        let store = DeviceStore::in_memory(enforcing());
        let (first, waiting) = (TestKey::new(), TestKey::new());
        register(&store, "acct", &first, true, Some(now_secs()))
            .await
            .unwrap();
        register(&store, "acct", &waiting, false, None)
            .await
            .unwrap();
        let before = store.proofs.lock().unwrap().used.len();
        assert_eq!(before, 2);
        // A device that waits for approval, and a key of another account.
        assert!(session(&store, "acct", &waiting).await.is_err());
        assert!(register(&store, "other", &first, true, Some(now_secs()))
            .await
            .is_err());
        assert_eq!(store.proofs.lock().unwrap().used.len(), before);
        session(&store, "acct", &first).await.unwrap();
        assert_eq!(store.proofs.lock().unwrap().used.len(), before + 1);
    }

    #[test]
    fn a_session_ended_before_the_journals_window_does_not_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let legacy = dir.path().join("s.json");
        let map = json!({"ended": {"account": "acct", "device": "dev_a", "expires": 1_000}});
        std::fs::write(&legacy, serde_json::to_vec(&map).unwrap()).unwrap();
        let mut raw = b"{\"end\":\"ended\"}\n".to_vec();
        for n in 0..100 {
            raw.extend(format!("{{\"end\":\"h{n}\"}}\n").into_bytes());
        }
        std::fs::write(&path, &raw).unwrap();
        for window in [500, 1 << 20] {
            let loaded = SessionLog::load(path.clone(), legacy.clone(), 100, window).unwrap();
            assert!(loaded.live.is_empty(), "window {window}");
            assert!(loaded.rewrite && loaded.legacy.is_some());
        }
        // Without a journal the map is what there is.
        std::fs::remove_file(&path).unwrap();
        let loaded = SessionLog::load(path, legacy, 100, 500).unwrap();
        assert!(loaded.live.contains_key("ended"));
    }

    #[test]
    fn expired_lines_leave_the_files_even_when_memory_trimmed_them_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = open_small(&path);
        let mut old = AuditEvent::new("machine_access");
        old.ts = now_secs() - 500 * 86_400;
        store.audit("expired-sub", old);
        for _ in 0..120 {
            store.audit("acct", AuditEvent::new("machine_access"));
        }
        store.flush();
        let on_disk = || {
            std::fs::read_to_string(AuditLog::path_for(&path))
                .unwrap()
                .contains("expired-sub")
        };
        assert!(store.audit_log("expired-sub", 1).is_empty());
        assert!(on_disk());
        store.trim_audit(400);
        store.flush();
        assert!(!on_disk());
    }

    #[test]
    fn an_old_audit_log_inside_the_devices_file_is_read_within_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let events: Vec<_> = (0..300)
            .map(|n| json!({"ts": 1_790_000_000u64 + n, "kind": "machine_access"}))
            .collect();
        let old = json!({
            "grace_started_at": 1_790_000_000u64,
            "devices": {},
            "audit": { "a": events.clone(), "b": events },
        });
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let store = open_small(&path);
        assert_within(&store, small());
        for account in ["a", "b"] {
            let log = store.audit_log(account, usize::MAX);
            assert!(log.len() > 20, "{account}: {}", log.len());
            assert_eq!(log.last().unwrap().ts, 1_790_000_299);
            assert!(store.verify_audit_chain(account).is_ok());
        }
    }

    #[test]
    fn live_sessions_are_bounded_per_account_and_overall() {
        let session = |account: &str, expires| Session {
            account: account.into(),
            device: "dev_a".into(),
            expires,
        };
        let mut live = HashMap::new();
        for n in 0..(MAX_SESSIONS_PER_ACCOUNT as u64 + 2) {
            live.insert(format!("h{n}"), session("busy", 1_000 + n));
        }
        live.insert("other".into(), session("quiet", 1));
        let mut ended = bound_sessions(&mut live, Some("busy"), MAX_SESSIONS, MAX_SESSION_BYTES);
        ended.sort();
        assert_eq!(ended, ["h0", "h1"], "only the busy account's, oldest first");
        assert!(live.contains_key("other"));
        bound_sessions(&mut live, None, 100, MAX_SESSION_BYTES);
        assert_eq!(live.len(), 90);
        assert!(!live.contains_key("other"), "closest to its end");
        bound_sessions(&mut live, None, 100, 2_000);
        assert!(!live.is_empty() && live.len() < 25, "{}", live.len());
    }

    #[test]
    fn a_huge_session_journal_is_read_from_its_end_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut raw = Vec::new();
        for n in 0..1_000u64 {
            let line = SessionLine::Open {
                open: format!("h{n}"),
                session: Session {
                    account: "acct".into(),
                    device: "dev_a".into(),
                    expires: if n % 2 == 0 { 10 } else { 1_000 },
                },
            };
            serde_json::to_writer(&mut raw, &line).unwrap();
            raw.push(b'\n');
        }
        raw.extend(b"{\"end\":\"h999\"}\n");
        std::fs::write(&path, raw).unwrap();
        let loaded = SessionLog::load(path, dir.path().join("none"), 100, 4_000).unwrap();
        assert!(loaded.rewrite, "the file shrinks to the live ones");
        assert!(loaded.log.lines < 100, "{}", loaded.log.lines);
        assert!(loaded.live.contains_key("h997"));
        assert!(!loaded.live.contains_key("h999") && !loaded.live.contains_key("h998"));
        assert!(!loaded.live.contains_key("h1"), "before the window");
    }

    #[test]
    fn old_entries_expire_by_age_and_the_chain_still_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let day = 86_400;
        let now = now_secs();
        for age_days in [500u64, 450, 410, 100, 1] {
            let mut event = AuditEvent::new("machine_access");
            event.ts = now - age_days * day;
            store.audit("acct", event);
        }
        let mut old = AuditEvent::new("machine_access");
        old.ts = now - 600 * day;
        store.audit("gone", old);
        assert_eq!(store.trim_audit(0), 0, "0 keeps everything");
        assert_eq!(store.trim_audit(400), 4, "3 of acct and all of gone");
        let log = store.audit_log("acct", 10);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].seq, 4, "seq is kept across the trim");
        assert!(store.verify_audit_chain("acct").is_ok());
        assert!(store.audit_log("gone", 10).is_empty());
        // The file no longer holds the expired lines, and survives a reopen.
        store.flush();
        let lines = std::fs::read_to_string(AuditLog::path_for(&path)).unwrap();
        assert_eq!(lines.lines().count(), 2, "{lines}");
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(reopened.audit_log("acct", 10).len(), 2);
        assert!(reopened.verify_audit_chain("acct").is_ok());
        // New events keep chaining from the retained tail.
        reopened.audit("acct", AuditEvent::new("machine_access"));
        assert!(reopened.verify_audit_chain("acct").is_ok());
        assert_eq!(reopened.audit_log("acct", 10).last().unwrap().seq, 6);
        assert_eq!(reopened.trim_audit(400), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_is_reported_until_one_succeeds() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = state.join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        store.audit("acct", AuditEvent::new("device_registered"));
        store.flush();
        assert!(store.writes_ok());
        // The volume goes read-only (or full): the next write fails.
        std::fs::remove_file(AuditLog::path_for(&path)).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        store.audit("acct", AuditEvent::new("machine_access"));
        store.flush();
        let blocked = !store.writes_ok();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root ignores directory permissions; nothing to check then.
        if blocked {
            assert_eq!(
                store.audit_log("acct", 10).len(),
                2,
                "the event stays in memory, for the rewrite"
            );
            store.audit("acct", AuditEvent::new("machine_access"));
            store.flush();
            assert!(store.writes_ok());
            // The file was rewritten whole: no entry is missing from the
            // chain on disk.
            drop(store);
            let reopened = DeviceStore::open(path, enforcing()).unwrap();
            assert_eq!(reopened.audit_log("acct", 10).len(), 3);
            assert!(reopened.verify_audit_chain("acct").is_ok());
        }
    }

    #[tokio::test]
    async fn sessions_survive_a_restart_but_not_a_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let laptop = TestKey::new();
        let phone = TestKey::new();
        register(&store, "acct", &laptop, true, Some(now_secs()))
            .await
            .unwrap();
        register(&store, "acct", &phone, true, Some(now_secs()))
            .await
            .unwrap();
        let laptop_session = session(&store, "acct", &laptop).await.unwrap();
        let phone_session = session(&store, "acct", &phone).await.unwrap();
        store.flush();
        let saved =
            std::fs::read_to_string(format!("{}{SESSIONS_FILE_SUFFIX}", path.display())).unwrap();
        assert!(
            !saved.contains(&laptop_session),
            "only token hashes are stored"
        );
        drop(store);

        let reopened = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(
            reopened.session_device("acct", &laptop_session),
            Some(laptop.id())
        );
        assert_eq!(reopened.session_device("other", &laptop_session), None);
        reopened
            .revoke("acct", &laptop.id(), &phone.id(), true)
            .await
            .unwrap();
        assert_eq!(reopened.session_device("acct", &phone_session), None);
        drop(reopened);
        let again = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(again.session_device("acct", &phone_session), None);
        assert_eq!(
            again.session_device("acct", &laptop_session),
            Some(laptop.id())
        );
    }

    #[tokio::test]
    async fn the_session_journal_appends_compacts_and_replaces_the_old_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let journal = PathBuf::from(format!("{}{SESSIONS_FILE_SUFFIX}", path.display()));
        let legacy = PathBuf::from(format!("{}{LEGACY_SESSIONS_FILE_SUFFIX}", path.display()));
        // An earlier relay's map of one live and one expired session.
        let now = now_secs();
        std::fs::write(
            &legacy,
            serde_json::to_vec(&json!({
                "live": {"account": "acct", "device": "dev_a", "expires": now + 600},
                "gone": {"account": "acct", "device": "dev_a", "expires": now - 1},
            }))
            .unwrap(),
        )
        .unwrap();
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert!(!legacy.exists(), "the old map is replaced by the journal");
        assert_eq!(
            std::fs::read_to_string(&journal).unwrap().lines().count(),
            1
        );
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        // Each session opened is one appended line.
        for _ in 0..3 {
            session(&store, "acct", &key).await.unwrap();
        }
        store.flush();
        assert_eq!(
            std::fs::read_to_string(&journal).unwrap().lines().count(),
            4
        );
        // A torn last line (a crash mid-append) is dropped at the next open.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        std::io::Write::write_all(&mut f, b"{\"open\":\"x").unwrap();
        drop(f);
        drop(store);
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let raw = std::fs::read_to_string(&journal).unwrap();
        assert!(raw.ends_with('\n') && !raw.contains("\"x"), "{raw}");
        assert_eq!(store.sessions.lock().unwrap().0.len(), 4);
        // Sessions that end make the journal compact to the live ones.
        store.sessions.lock().unwrap().1.compact_slack = 8;
        let phone = TestKey::new();
        register(&store, "acct", &phone, true, Some(now_secs()))
            .await
            .unwrap();
        for _ in 0..40 {
            session(&store, "acct", &phone).await.unwrap();
        }
        store
            .revoke("acct", &key.id(), &phone.id(), true)
            .await
            .unwrap();
        let live = store.sessions.lock().unwrap().0.len();
        assert_eq!(live, 4);
        store.flush();
        let lines = std::fs::read_to_string(&journal).unwrap().lines().count();
        assert_eq!(lines, live, "compacted to the live sessions");
        drop(store);
        let again = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(again.sessions.lock().unwrap().0.len(), live);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_audit_write_keeps_the_event_and_a_refused_change_is_undone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let storage = Arc::new(Storage::new(Some(state.clone()), Default::default()));
        let path = state.join("devices.json");
        let store = DeviceStore::open_with(path.clone(), enforcing(), storage.clone()).unwrap();
        store.audit("acct", AuditEvent::new("device_registered"));
        store.flush();
        std::fs::remove_file(AuditLog::path_for(&path)).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        store.audit("acct", AuditEvent::new("machine_access"));
        let registered = register(&store, "acct", &TestKey::new(), true, Some(now_secs())).await;
        store.flush();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root ignores directory permissions; nothing to check then.
        if storage.failures(store::AUDIT) > 0 {
            assert_eq!(storage.audit_dropped_total(), 0, "kept for the rewrite");
            assert_eq!(store.audit_log("acct", 10).len(), 2);
            assert!(
                matches!(registered, Err(DeviceError::Storage(_))),
                "{registered:?}"
            );
            assert!(storage.failures(store::DEVICES) >= 1);
            assert!(!store.writes_ok());
            assert!(
                store.list("acct").is_empty(),
                "a refused change is not made"
            );
            let (ready, body) = storage.report();
            assert!(!ready);
            assert_eq!(body["audit_events_dropped"], 0);
        }
    }

    #[test]
    fn opening_removes_temp_files_an_interrupted_write_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let stale = dir.path().join(".devices.json.6852b0d9e7d6.tmp");
        std::fs::write(&stale, vec![b'{'; 4096]).unwrap();
        let store = DeviceStore::open(path, enforcing()).unwrap();
        assert!(!stale.exists());
        drop(store);
    }

    #[tokio::test]
    async fn erasing_an_account_drops_its_chain_and_leaves_other_chains_verifying() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let (ada_key, bob_key) = (TestKey::new(), TestKey::new());
        let fresh = Some(now_secs() - 5);
        register(&store, "ada-sub", &ada_key, true, fresh)
            .await
            .unwrap();
        register(&store, "bob-sub", &bob_key, true, fresh)
            .await
            .unwrap();
        let ada_session = session(&store, "ada-sub", &ada_key).await.unwrap();
        let bob_session = session(&store, "bob-sub", &bob_key).await.unwrap();
        // Interleaved events: the two chains grow side by side in one file.
        for _ in 0..3 {
            store.audit(
                "ada-sub",
                AuditEvent::new("machine_access").subject("ada@example.test"),
            );
            store.audit("bob-sub", AuditEvent::new("machine_access"));
        }
        store.audit_throttled(
            "access:ada-sub:d:m",
            "ada-sub",
            AuditEvent::new("machine_access"),
        );
        let bob_before = store.audit_log("bob-sub", 1000);
        assert!(store.verify_audit_chain("bob-sub").is_ok());

        let erased = store.erase_account("ada-sub", &[]).await.unwrap();
        assert_eq!(erased.devices, 1);
        assert_eq!(erased.sessions, 1);
        assert!(erased.audit_entries >= 7, "{erased:?}");
        assert!(store.list("ada-sub").is_empty());
        assert!(store.get(&ada_key.id()).is_none());
        assert!(store.session_device("ada-sub", &ada_session).is_none());
        assert!(store.audit_log("ada-sub", 1000).is_empty());
        // Bob's devices, session and chain are untouched, and still verify.
        assert_eq!(store.list("bob-sub").len(), 1);
        assert!(store.session_device("bob-sub", &bob_session).is_some());
        assert_eq!(store.audit_log("bob-sub", 1000), bob_before);
        assert!(store.verify_audit_chain("bob-sub").is_ok());
        // Nothing of Ada is left on disk: not in the devices file, the audit
        // log, or the session journal.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let p = entry.unwrap().path();
            if p.is_file() {
                let raw = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
                assert!(
                    !raw.contains("ada-sub"),
                    "{} still names the account",
                    p.display()
                );
            }
        }
        // Again: nothing to do, same answer; and it survives a restart.
        assert_eq!(
            store.erase_account("ada-sub", &[]).await.unwrap(),
            DeviceErase::default()
        );
        assert_eq!(
            store.erase_account("nobody", &[]).await.unwrap(),
            DeviceErase::default()
        );
        drop(store);
        let again = DeviceStore::open(path, enforcing()).unwrap();
        assert!(again.list("ada-sub").is_empty());
        assert!(again.audit_log("ada-sub", 1000).is_empty());
        assert_eq!(again.audit_log("bob-sub", 1000), bob_before);
        assert!(again.verify_audit_chain("bob-sub").is_ok());
        // A new account with the same id starts a fresh chain.
        again.audit("ada-sub", AuditEvent::new("device_registered"));
        assert!(again.verify_audit_chain("ada-sub").is_ok());
    }

    #[tokio::test]
    async fn erasing_an_account_rewrites_the_entries_naming_it_in_other_chains() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let emails = vec!["ada@example.test".to_owned()];
        store.audit("bob-sub", AuditEvent::new("device_registered"));
        store.audit(
            "bob-sub",
            AuditEvent::new("shared_access")
                .machine("m1")
                .subject("Ada@Example.test"),
        );
        store.audit("bob-sub", AuditEvent::new("share_added").subject("ada-sub"));
        store.audit("bob-sub", AuditEvent::new("machine_access"));
        store.audit("cy-sub", AuditEvent::new("machine_access"));
        let cy_before = store.audit_log("cy-sub", 100);
        let bob_before = store.audit_log("bob-sub", 100);

        let erased = store.erase_account("ada-sub", &emails).await.unwrap();
        assert_eq!(erased.audit_rewritten, 2);
        let bob = store.audit_log("bob-sub", 100);
        assert!(store.verify_audit_chain("bob-sub").is_ok());
        assert_eq!(bob.len(), 4);
        assert_eq!(
            bob[0], bob_before[0],
            "entries before the first change are kept"
        );
        assert_eq!(bob[1].subject.as_deref(), Some("deleted account"));
        assert_eq!(bob[1].machine.as_deref(), Some("m1"));
        assert_eq!(bob[2].subject.as_deref(), Some("deleted account"));
        assert_ne!(
            bob[3].hash, bob_before[3].hash,
            "later entries are re-chained"
        );
        assert_eq!(bob[3].event, bob_before[3].event);
        // An unrelated chain is untouched, byte for byte.
        assert_eq!(store.audit_log("cy-sub", 100), cy_before);
        assert!(store.verify_audit_chain("cy-sub").is_ok());
        for e in std::fs::read_dir(dir.path()).unwrap() {
            let raw = std::fs::read(e.unwrap().path()).unwrap();
            let raw = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            assert!(
                !raw.contains("ada-sub") && !raw.contains("ada@example"),
                "left on disk"
            );
        }
        // Idempotent, and persisted: a restart loads a chain that verifies.
        let again = store.erase_account("ada-sub", &emails).await.unwrap();
        assert_eq!(again, DeviceErase::default());
        assert_eq!(store.audit_log("bob-sub", 100), bob);
        drop(store);
        let reopened = DeviceStore::open(path, enforcing()).unwrap();
        assert_eq!(reopened.audit_log("bob-sub", 100), bob);
        assert!(reopened.verify_audit_chain("bob-sub").is_ok());
    }

    #[test]
    fn audit_is_bounded_and_throttled() {
        let store = DeviceStore::in_memory(DevicePolicy::default());
        for _ in 0..(AUDIT_LIMIT + 10) {
            store.audit("acct", AuditEvent::new("machine_access"));
        }
        assert_eq!(store.audit_log("acct", usize::MAX).len(), AUDIT_LIMIT);
        let other = DeviceStore::in_memory(with_grace());
        other.audit_throttled("k", "acct", AuditEvent::new("machine_access"));
        other.audit_throttled("k", "acct", AuditEvent::new("machine_access"));
        other.audit_throttled("k2", "acct", AuditEvent::new("machine_access"));
        assert_eq!(other.audit_log("acct", 100).len(), 2);
    }

    #[test]
    fn the_audit_log_is_a_verifiable_hash_chain() {
        let store = DeviceStore::in_memory(DevicePolicy::default());
        store.audit("acct", AuditEvent::new("device_registered"));
        store.audit("acct", AuditEvent::new("device_enrolled"));
        store.audit("acct", AuditEvent::new("device_session"));
        assert!(store.verify_audit_chain("acct").is_ok());
        // Untouched, or a different, empty account: also fine.
        assert!(store.verify_audit_chain("nobody").is_ok());

        let log = store.audit_log("acct", 100);
        assert_eq!(log[0].prev, AUDIT_GENESIS);
        assert_eq!(log[1].prev, log[0].hash);
        assert_eq!(log[2].prev, log[1].hash);
        assert_ne!(log[0].hash, log[1].hash);

        // Editing the middle entry's content breaks the chain from there:
        // its own hash/mac no longer match, and the entry after it no
        // longer chains from a hash that is still valid.
        let mut tampered = store.audit.lock().unwrap();
        tampered.logs.get_mut("acct").unwrap()[1].event.kind = "device_revoked".into();
        drop(tampered);
        let err = store.verify_audit_chain("acct").unwrap_err();
        assert_eq!(err.seq, 2);
        assert_eq!(err.reason, "mac");

        // The wrong key never verifies any of it, even untampered.
        let store2 = DeviceStore::in_memory(DevicePolicy::default());
        store2.audit("acct", AuditEvent::new("device_registered"));
        let wrong_key = [7u8; 32];
        let log = store2.audit_log("acct", 100);
        assert!(super::verify_audit_chain(&log, &wrong_key).is_err());
        assert!(store2.verify_audit_chain("acct").is_ok());
    }

    #[test]
    fn an_edited_log_file_does_not_verify_without_the_audit_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), DevicePolicy::default()).unwrap();
        store.audit("acct", AuditEvent::new("device_registered"));
        store.audit("acct", AuditEvent::new("device_enrolled"));
        drop(store);

        // Someone with only the state files (a backup, a disk snapshot)
        // edits an event and recomputes the plain hash chain (no secret
        // needed for that much), but cannot reproduce a valid mac without
        // the audit key, which lives in a separate file.
        let log_path = AuditLog::path_for(&path);
        let raw = std::fs::read_to_string(&log_path).unwrap();
        let mut entries: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        entries[0]["kind"] = "device_revoked".into();
        let seq = entries[0]["seq"].as_u64().unwrap();
        let event: AuditEvent = serde_json::from_value(entries[0].clone()).unwrap();
        let hash = chain_hash(AUDIT_GENESIS, seq, &event);
        entries[0]["hash"] = hash.clone().into();
        entries[1]["prev"] = hash.into();
        let edited: String = entries.iter().map(|e| format!("{e}\n")).collect();
        std::fs::write(&log_path, edited).unwrap();

        let reopened = DeviceStore::open(path, DevicePolicy::default()).unwrap();
        // The mac on the edited entry no longer matches (it was never
        // recomputed, since that needs the audit key), so the chain still
        // does not verify.
        assert!(reopened.verify_audit_chain("acct").is_err());
    }

    #[tokio::test]
    async fn a_fresh_sign_in_enrolls_another_device_but_a_stale_one_does_not() {
        let store = DeviceStore::in_memory(enforcing());
        let first = TestKey::new();
        register_on(
            &store,
            "acct",
            &first,
            true,
            Some(now_secs()),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        // A long-lived session (signed in an hour ago).await does not enroll a
        // second device: it waits for an approval.
        let second = TestKey::new();
        let stale = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs() - 3600),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(stale.device.state(now_secs()), DeviceState::Pending);
        assert!(stale.code.is_some());
        // Nor does a sign-in without an auth_time claim, or one that did not
        // ask to enroll.
        assert!(
            register_on(&store, "acct", &second, true, None, true, None, true)
                .await
                .unwrap()
                .code
                .is_some()
        );
        assert!(register_on(
            &store,
            "acct",
            &second,
            false,
            Some(now_secs()),
            true,
            None,
            true
        )
        .await
        .unwrap()
        .code
        .is_some());
        // A fresh sign-in (verified email) enrolls it at once.
        let fresh = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs() - 5),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fresh.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(fresh.device.enrolled_by.as_deref(), Some(BY_FRESH_SIGN_IN));
        assert!(fresh.device.strong);
        assert!(fresh.code.is_none());
        assert!(session(&store, "acct", &second).await.is_ok());
        // Both devices stay: different machines (none reported).
        assert!(store.get(&first.id()).unwrap().revoked_at.is_none());
        // Audited as enrolled by a fresh sign-in.
        let log = store.audit_log("acct", 100);
        let enrolled = log.iter().rfind(|e| e.kind == "device_enrolled").unwrap();
        assert_eq!(enrolled.device.as_deref(), Some(second.id().as_str()));
        assert_eq!(enrolled.subject.as_deref(), Some(BY_FRESH_SIGN_IN));
        assert_eq!(
            enrolled.detail.as_deref(),
            Some("enrolled by fresh sign-in (new device of the account)")
        );
    }

    /// The default policy: a fresh interactive sign-in enrolls another
    /// device of the account at once, whether or not the issuer marked the
    /// email verified or the token proves MFA (a social login on Keycloak:
    /// `acr` "1", no `amr`, `email_verified` false).
    #[tokio::test]
    async fn a_fresh_sign_in_enrolls_a_second_device_without_verified_email_or_mfa() {
        let store = DeviceStore::in_memory(enforcing());
        assert!(!store.policy().require_approval);
        let first = TestKey::new();
        register(&store, "acct", &first, true, Some(now_secs()))
            .await
            .unwrap();
        assert!(store.get(&first.id()).unwrap().strong);
        // Seconds-old sign-in on a second Mac: enrolled, no code.
        let second = TestKey::new();
        let r = register(&store, "acct", &second, true, Some(now_secs() - 5))
            .await
            .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(r.device.enrolled_by.as_deref(), Some(BY_FRESH_SIGN_IN));
        assert!(r.code.is_none());
        assert!(r.superseded.is_empty());
        assert!(session(&store, "acct", &second).await.is_ok());
        assert!(store.get(&first.id()).unwrap().revoked_at.is_none());
        let log = store.audit_log("acct", 100);
        let enrolled = log.iter().rfind(|e| e.kind == "device_enrolled").unwrap();
        assert_eq!(enrolled.device.as_deref(), Some(second.id().as_str()));
        assert_eq!(enrolled.subject.as_deref(), Some(BY_FRESH_SIGN_IN));
        assert_eq!(
            enrolled.detail.as_deref(),
            Some("enrolled by fresh sign-in (new device of the account)")
        );
        // The account's first device was not a "new device of the account".
        let first_enrolled = log.iter().find(|e| e.kind == "device_enrolled").unwrap();
        assert_eq!(
            first_enrolled.detail.as_deref(),
            Some("enrolled by fresh sign-in")
        );
        // A long-lived (refreshed) session still needs an approval, as does
        // a token without auth_time or a register that did not ask.
        let third = TestKey::new();
        let stale = register(&store, "acct", &third, true, Some(now_secs() - 3600))
            .await
            .unwrap();
        assert_eq!(stale.device.state(now_secs()), DeviceState::Pending);
        assert!(stale.code.is_some());
        assert!(register(&store, "acct", &third, true, None)
            .await
            .unwrap()
            .code
            .is_some());
        assert!(register(&store, "acct", &third, false, Some(now_secs()))
            .await
            .unwrap()
            .code
            .is_some());
        assert!(session(&store, "acct", &third).await.is_err());
        // Just past the bootstrap window is stale too.
        let window = store.policy().bootstrap_max_auth_age_secs;
        assert!(
            register(&store, "acct", &third, true, Some(now_secs() - window - 5))
                .await
                .unwrap()
                .code
                .is_some()
        );
    }

    /// Registers `key` on a fresh sign-in (verified email) as a phone or a
    /// computer, as the relay does for a token issued to a phone client.
    async fn register_class(
        store: &DeviceStore,
        account: &str,
        key: &TestKey,
        phone: bool,
        mfa: bool,
        platform: &str,
    ) -> Registered {
        let ts = store.now();
        let public = key.public();
        let sig = key.sign(&register_message(&key.id(), ts));
        store
            .register(&Registration {
                account,
                user: account,
                public_key: &public,
                name: "device",
                platform,
                machine_id: None,
                ts,
                sig: &sig,
                bootstrap: true,
                auth_time: Some(ts),
                email_verified: true,
                mfa,
                phone,
                capabilities: None,
                client_ip: None,
            })
            .await
            .unwrap()
    }

    #[test]
    fn the_approval_value_is_parsed_strictly() {
        for v in ["true", "TRUE", "on", "yes", "1", " true "] {
            assert_eq!(DevicePolicy::parse_approval(v), Ok((true, false)), "{v}");
        }
        for v in ["false", "off", "no", "0", ""] {
            assert_eq!(DevicePolicy::parse_approval(v), Ok((false, false)), "{v}");
        }
        assert_eq!(DevicePolicy::parse_approval("phones"), Ok((true, true)));
        assert_eq!(DevicePolicy::parse_approval(" Phones "), Ok((true, true)));
        for v in ["phone", "maybe", "2", "computers"] {
            assert!(DevicePolicy::parse_approval(v).is_err(), "{v}");
        }
    }

    #[test]
    fn phones_scope_fails_closed_without_phone_clients() {
        let some = vec!["cua-spaces-mobile".to_owned()];
        assert!(DevicePolicy::check_approval_scope(true, Some(&some)).is_ok());
        assert!(DevicePolicy::check_approval_scope(true, Some(&[])).is_err());
        assert!(DevicePolicy::check_approval_scope(true, None).is_err());
        // Other values never need phone clients.
        assert!(DevicePolicy::check_approval_scope(false, None).is_ok());
    }

    /// {mode} x {phone, computer} x {account already has an enrolled device,
    /// or not} x {MFA, or not}: whether a fresh sign-in enrolls the new
    /// device at once (`true`) or leaves it waiting for an approval.
    #[tokio::test]
    async fn approval_mode_matrix_for_a_new_device() {
        // (require_approval, phones_only)
        let modes = [
            ("false", (false, false)),
            ("true", (true, false)),
            ("phones", (true, true)),
        ];
        for (name, (require, phones_only)) in modes {
            for phone in [true, false] {
                for has_device in [false, true] {
                    for mfa in [false, true] {
                        let store = DeviceStore::in_memory(DevicePolicy {
                            require_approval: require,
                            approval_phones_only: phones_only,
                            ..enforcing()
                        });
                        if has_device {
                            let first = TestKey::new();
                            let r =
                                register_class(&store, "acct", &first, false, false, "macos").await;
                            assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
                        }
                        let key = TestKey::new();
                        let platform = if phone { "ios" } else { "macos" };
                        let r = register_class(&store, "acct", &key, phone, mfa, platform).await;
                        let strict = require && (phone || !phones_only);
                        let expect = !has_device || !strict || mfa;
                        let got = r.device.state(now_secs()) == DeviceState::Enrolled;
                        assert_eq!(
                            got, expect,
                            "mode={name} phone={phone} has_device={has_device} mfa={mfa}"
                        );
                        assert_eq!(r.code.is_some(), !expect);
                        assert_eq!(r.device.is_phone(), phone);
                    }
                }
            }
        }
    }

    /// Under `phones` a phone must be approved by an enrolled device while a
    /// computer still enrolls on its fresh sign-in, and the approval then
    /// works as before.
    #[tokio::test]
    async fn phones_scope_holds_a_new_phone_for_approval_but_not_a_computer() {
        let store = DeviceStore::in_memory(DevicePolicy {
            require_approval: true,
            approval_phones_only: true,
            ..enforcing()
        });
        let first = TestKey::new();
        register_class(&store, "acct", &first, false, false, "macos").await;
        let runner = TestKey::new();
        let r = register_class(&store, "acct", &runner, false, false, "linux").await;
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        assert!(session(&store, "acct", &runner).await.is_ok());
        let phone = TestKey::new();
        let r = register_class(&store, "acct", &phone, true, false, "ios").await;
        let code = r.code.expect("waits for approval");
        let err = session(&store, "acct", &phone).await.unwrap_err();
        assert!(
            matches!(&err, DeviceError::Forbidden(m) if m.contains("waiting for approval")),
            "{err:?}"
        );
        // A phone claim is sticky and registering again on a fresh sign-in
        // does not skip the approval.
        let again = register_class(&store, "acct", &phone, true, false, "macos").await;
        assert_eq!(again.device.state(now_secs()), DeviceState::Pending);
        assert_ne!(again.code.as_deref(), Some(code.as_str()), "a new code");
        store
            .approve("acct", &first.id(), again.code.as_deref(), None, true)
            .await
            .unwrap();
        assert!(session(&store, "acct", &phone).await.is_ok());
    }

    /// The 30-day idle rule applies per class: after the enrollment ran
    /// out, a fresh sign-in re-verifies a computer under `phones` but not a
    /// phone, and the messages say what is needed.
    #[tokio::test]
    async fn phones_scope_applies_the_idle_rule_to_phones_only() {
        const START: u64 = 1_800_000_000;
        const TTL: u64 = 10;
        let store = DeviceStore::in_memory_at(
            DevicePolicy {
                require_approval: true,
                approval_phones_only: true,
                ttl_secs: TTL,
                ..enforcing()
            },
            START,
        );
        let anchor = TestKey::new();
        register_class(&store, "acct", &anchor, false, false, "macos").await;
        let computer = TestKey::new();
        let phone = TestKey::new();
        register_class(&store, "acct", &computer, false, false, "linux").await;
        // The phone enrolls through the anchor (approval), as in production.
        let code = register_class(&store, "acct", &phone, true, false, "ios")
            .await
            .code
            .unwrap();
        store
            .approve("acct", &anchor.id(), Some(&code), None, false)
            .await
            .unwrap();
        let before_expiry = store.advance_now(TTL - 1);
        for k in [&anchor, &computer, &phone] {
            assert_eq!(
                store.get(&k.id()).unwrap().state(before_expiry),
                DeviceState::Enrolled
            );
        }
        let now = store.advance_now(1);
        for k in [&anchor, &computer, &phone] {
            assert_eq!(store.get(&k.id()).unwrap().state(now), DeviceState::Expired);
        }
        // Keep one live strong device so "first device" cannot apply.
        let live = TestKey::new();
        assert_eq!(
            register_class(&store, "acct", &live, false, false, "macos")
                .await
                .device
                .state(now),
            DeviceState::Enrolled
        );
        let r = register_class(&store, "acct", &computer, false, false, "linux").await;
        assert_eq!(
            r.device.state(now),
            DeviceState::Enrolled,
            "computer re-verifies"
        );
        let r = register_class(&store, "acct", &phone, true, false, "ios").await;
        assert_eq!(
            r.device.state(now),
            DeviceState::Expired,
            "phone needs approval"
        );
        assert!(r.code.is_some());
        let err = session(&store, "acct", &phone).await.unwrap_err();
        assert!(
            matches!(&err, DeviceError::Forbidden(m) if m.contains("needs re-verification")),
            "{err:?}"
        );
    }

    /// `require_approval` restores the strict rule: a fresh sign-in enrolls
    /// the first device, but a brand-new second one needs an approval
    /// unless the token proves MFA with a verified email.
    #[tokio::test]
    async fn the_strict_switch_requires_approval_for_a_brand_new_device() {
        let store = DeviceStore::in_memory(DevicePolicy {
            require_approval: true,
            ..enforcing()
        });
        let first = TestKey::new();
        let r = register(&store, "acct", &first, true, Some(now_secs()))
            .await
            .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        let second = TestKey::new();
        let pending = register(&store, "acct", &second, true, Some(now_secs()))
            .await
            .unwrap();
        assert_eq!(pending.device.state(now_secs()), DeviceState::Pending);
        assert!(pending.code.is_some());
        let err = session(&store, "acct", &second).await.unwrap_err();
        assert!(
            matches!(&err, DeviceError::Forbidden(m) if m.contains("waiting for approval")),
            "{err:?}"
        );
        // Verified email alone is not enough; with MFA it is.
        let r = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs()),
            true,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(r.code.is_some());
        let r = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs()),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        // Or an approval from an enrolled device.
        let third = TestKey::new();
        let code = register(&store, "acct", &third, true, Some(now_secs()))
            .await
            .unwrap()
            .code
            .unwrap();
        store
            .approve("acct", &first.id(), Some(&code), None, true)
            .await
            .unwrap();
        assert!(session(&store, "acct", &third).await.is_ok());
    }

    /// A session renews the enrollment (sliding), persisting only a move
    /// worth recording, and never revives an expired device.
    #[tokio::test]
    async fn a_session_slides_the_enrollment_but_does_not_revive_an_expired_device() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let ttl = store.policy().ttl_secs;
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        let set_until = |until: u64| {
            store
                .state
                .lock()
                .unwrap()
                .devices
                .get_mut(&key.id())
                .unwrap()
                .enrolled_until = Some(until);
        };
        let until = || store.get(&key.id()).unwrap().enrolled_until.unwrap();
        // Three days left: a session moves the end to a full TTL from now,
        // on disk too.
        set_until(now_secs() + 3 * 86_400);
        session(&store, "acct", &key).await.unwrap();
        let renewed = until();
        assert!(renewed + 5 >= now_secs() + ttl, "{renewed}");
        let reopened = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(
            reopened.get(&key.id()).unwrap().enrolled_until,
            Some(renewed)
        );
        drop(reopened);
        // Within a day of a full TTL: left as it is.
        let near = now_secs() + ttl - 3600;
        set_until(near);
        session(&store, "acct", &key).await.unwrap();
        assert_eq!(until(), near);
        // Expired: no session, no renewal; re-verification is still due.
        let past = now_secs() - 1;
        set_until(past);
        let err = session(&store, "acct", &key).await.unwrap_err();
        assert!(
            matches!(&err, DeviceError::ReauthRequired(m) if m.contains("sign in again")),
            "{err:?}"
        );
        assert_eq!(until(), past);
        assert_eq!(
            store.get(&key.id()).unwrap().state(now_secs()),
            DeviceState::Expired
        );
        // A revoked device is not renewed either.
        let other = TestKey::new();
        register(&store, "acct", &other, true, Some(now_secs()))
            .await
            .unwrap();
        set_until(now_secs() + 3 * 86_400);
        session(&store, "acct", &key).await.unwrap();
        store
            .revoke("acct", &other.id(), &key.id(), true)
            .await
            .unwrap();
        let revoked_until = until();
        assert!(session(&store, "acct", &key).await.is_err());
        assert_eq!(until(), revoked_until);
    }

    /// CUA-2323: a session that renews nothing does not rewrite the
    /// devices file (a reconnecting fleet opened several a second, each a
    /// full rewrite and fsync under the devices lock), and its audit line
    /// is throttled per device.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_that_renews_nothing_leaves_the_devices_file_alone() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let key = TestKey::new();
        register(&store, "acct", &key, true, Some(now_secs()))
            .await
            .unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();
        let raw = std::fs::read(&path).unwrap();
        for _ in 0..5 {
            session(&store, "acct", &key).await.unwrap();
        }
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), before);
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        assert!(store.get(&key.id()).unwrap().last_seen.is_some());
        let sessions = store
            .audit_log("acct", 100)
            .iter()
            .filter(|e| e.kind == "device_session")
            .count();
        assert_eq!(sessions, 1);
    }

    #[tokio::test]
    async fn strict_a_waiting_device_does_not_let_in_a_second_key_of_its_machine() {
        let store = DeviceStore::in_memory(DevicePolicy {
            require_approval: true,
            ..enforcing()
        });
        let at = Some(now_secs());
        let first = TestKey::new();
        register_on(&store, "acct", &first, true, at, true, Some("hw-1"), true)
            .await
            .unwrap();
        // Two keys that name the same new machine: both wait.
        for key in [TestKey::new(), TestKey::new()] {
            let r = register_on(&store, "acct", &key, true, at, true, Some("hw-x"), false)
                .await
                .unwrap();
            assert_eq!(r.device.state(now_secs()), DeviceState::Pending);
            assert!(r.code.is_some());
        }
        // A new key of the enrolled machine is a re-key.
        let again = TestKey::new();
        let r = register_on(&store, "acct", &again, true, at, true, Some("hw-1"), false)
            .await
            .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(r.superseded, vec![first.id()]);
    }

    #[tokio::test]
    async fn strict_a_brand_new_device_needs_mfa_or_approval_once_the_account_has_a_strong_device()
    {
        let store = DeviceStore::in_memory(DevicePolicy {
            require_approval: true,
            ..enforcing()
        });
        let first = TestKey::new();
        register_on(
            &store,
            "acct",
            &first,
            true,
            Some(now_secs()),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        assert!(store.get(&first.id()).unwrap().strong);
        // A second, unrelated device (no machine id in common): a fresh
        // sign-in with a verified email but NO proof of a second factor is
        // no longer enough on its own (S4) -- it waits for approval.
        let second = TestKey::new();
        let pending = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs()),
            true,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(pending.device.state(now_secs()), DeviceState::Pending);
        assert!(pending.code.is_some());
        // The same fresh sign-in, this time proving MFA, enrolls it at once.
        let enrolled = register_on(
            &store,
            "acct",
            &second,
            true,
            Some(now_secs()),
            true,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(enrolled.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(
            enrolled.device.enrolled_by.as_deref(),
            Some(BY_FRESH_SIGN_IN)
        );
        assert!(enrolled.device.strong);
        // Or, without MFA, an approval from the first (enrolled) device
        // still works, exactly like before.
        let third = TestKey::new();
        let code = register_on(&store, "acct", &third, false, None, true, None, false)
            .await
            .unwrap()
            .code
            .unwrap();
        let approved = store
            .approve("acct", &first.id(), Some(&code), None, true)
            .await
            .unwrap();
        assert_eq!(approved.state(now_secs()), DeviceState::Enrolled);
    }

    #[tokio::test]
    async fn a_new_key_of_the_same_machine_replaces_the_old_record() {
        let store = DeviceStore::in_memory(enforcing());
        let old = TestKey::new();
        let other_machine = TestKey::new();
        register_on(
            &store,
            "acct",
            &old,
            true,
            Some(now_secs()),
            true,
            Some("hw-1"),
            true,
        )
        .await
        .unwrap();
        register_on(
            &store,
            "acct",
            &other_machine,
            true,
            Some(now_secs()),
            true,
            Some("hw-2"),
            true,
        )
        .await
        .unwrap();
        let old_session = session(&store, "acct", &old).await.unwrap();

        // Another build on the same machine made a new key: registered
        // without a fresh sign-in it waits, and replaces nothing yet.
        let new = TestKey::new();
        let pending = register_on(
            &store,
            "acct",
            &new,
            true,
            Some(now_secs() - 3600),
            true,
            Some("hw-1"),
            true,
        )
        .await
        .unwrap();
        assert!(pending.code.is_some());
        assert!(pending.superseded.is_empty());
        assert_eq!(
            store.get(&old.id()).unwrap().state(now_secs()),
            DeviceState::Enrolled
        );

        // A fresh sign-in enrolls it and it replaces the old key.
        let r = register_on(
            &store,
            "acct",
            &new,
            true,
            Some(now_secs()),
            true,
            Some(" hw-1 "),
            true,
        )
        .await
        .unwrap();
        assert_eq!(r.device.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(r.superseded, vec![old.id()]);
        let replaced = store.get(&old.id()).unwrap();
        assert_eq!(replaced.state(now_secs()), DeviceState::Revoked);
        assert_eq!(replaced.superseded_by.as_deref(), Some(new.id().as_str()));
        // Its session ends; the other machine's device is untouched.
        assert!(store.session_device("acct", &old_session).is_none());
        assert_eq!(
            store.get(&other_machine.id()).unwrap().state(now_secs()),
            DeviceState::Enrolled
        );
        // The machine lists once.
        let ids: Vec<_> = store.list("acct").into_iter().map(|d| d.id).collect();
        assert!(ids.contains(&new.id()) && ids.contains(&other_machine.id()));
        assert!(!ids.contains(&old.id()));
        // Audited.
        let rekeyed = store
            .audit_log("acct", 100)
            .into_iter()
            .find(|e| e.kind == "device_rekeyed")
            .unwrap();
        assert_eq!(rekeyed.device.as_deref(), Some(new.id().as_str()));
        assert_eq!(rekeyed.subject.as_deref(), Some(old.id().as_str()));
        // The replaced key cannot come back.
        let err = register_on(
            &store,
            "acct",
            &old,
            true,
            Some(now_secs()),
            true,
            Some("hw-1"),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, DeviceError::Revoked(m) if m.contains("replaced by")),
            "{err:?}"
        );

        // An approval replaces too.
        let newer = TestKey::new();
        let code = register_on(
            &store,
            "acct",
            &newer,
            false,
            None,
            true,
            Some("hw-2"),
            true,
        )
        .await
        .unwrap()
        .code
        .unwrap();
        store
            .approve("acct", &new.id(), Some(&code), None, true)
            .await
            .unwrap();
        assert_eq!(
            store
                .get(&other_machine.id())
                .unwrap()
                .superseded_by
                .as_deref(),
            Some(newer.id().as_str())
        );

        // The same machine id on another account is a different machine.
        let theirs = TestKey::new();
        let r = register_on(
            &store,
            "bob",
            &theirs,
            true,
            Some(now_secs()),
            true,
            Some("hw-1"),
            true,
        )
        .await
        .unwrap();
        assert!(r.superseded.is_empty());
        assert_ne!(
            store.get(&theirs.id()).unwrap().machine,
            store.get(&new.id()).unwrap().machine
        );
        assert!(machine_key("acct", "").is_none());
        assert!(machine_key("acct", &"x".repeat(200)).is_none());
    }

    #[tokio::test]
    async fn a_fresh_sign_in_re_verifies_and_renews_only_once_per_sign_in() {
        const START: u64 = 1_800_000_000;
        const TTL: u64 = 10;
        let store = DeviceStore::in_memory_at(
            DevicePolicy {
                grace_secs: 0,
                ttl_secs: TTL,
                ..DevicePolicy::default()
            },
            START,
        );
        let a = TestKey::new();
        let b = TestKey::new();
        register_on(&store, "acct", &a, true, Some(START), true, None, true)
            .await
            .unwrap();
        register_on(&store, "acct", &b, true, Some(START), true, None, true)
            .await
            .unwrap();
        let before_expiry = store.advance_now(TTL - 1);
        assert_eq!(
            store.get(&b.id()).unwrap().state(before_expiry),
            DeviceState::Enrolled
        );
        let now = store.advance_now(1);
        // Both expired: re-verification is due (one approval, or a sign-in).
        assert_eq!(store.get(&b.id()).unwrap().state(now), DeviceState::Expired);
        assert!(session(&store, "acct", &b).await.is_err());
        // A new sign-in re-verifies it.
        let signed_in = now;
        let r = register_on(&store, "acct", &b, true, Some(signed_in), true, None, true)
            .await
            .unwrap();
        assert_eq!(r.device.state(now), DeviceState::Enrolled);
        let until = r.device.enrolled_until;
        // Registering again with the same sign-in (even a second later) keeps the enrollment.
        let later = store.advance_now(1);
        let again = register_on(&store, "acct", &b, true, Some(signed_in), true, None, true)
            .await
            .unwrap();
        assert_eq!(again.device.state(later), DeviceState::Enrolled);
        assert_eq!(again.device.enrolled_until, until);
        assert_eq!(
            store
                .audit_log("acct", 100)
                .iter()
                .filter(|e| e.kind == "device_enrolled" && e.device.as_deref() == Some(&b.id()))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn approve_takes_a_device_id_for_a_code_and_explains_an_unknown_code() {
        let store = DeviceStore::in_memory(enforcing());
        let a = TestKey::new();
        let b = TestKey::new();
        register(&store, "acct", &a, true, Some(now_secs()))
            .await
            .unwrap();
        register(&store, "acct", &b, false, None).await.unwrap();
        let err = store
            .approve("acct", &a.id(), Some("ZZZZ-ZZZZ"), None, true)
            .await
            .unwrap_err();
        assert_eq!(err, DeviceError::CodeNotFound);
        assert!(err.to_string().contains("approve by id"), "{err}");
        // `cua devices approve dev_…` sends the id as the code.
        let approved = store
            .approve("acct", &a.id(), Some(&format!(" {} ", b.id())), None, true)
            .await
            .unwrap();
        assert_eq!(approved.id, b.id());
        assert_eq!(approved.state(now_secs()), DeviceState::Enrolled);
        assert_eq!(
            store
                .approve(
                    "acct",
                    &a.id(),
                    Some("dev_000000000000000000000000"),
                    None,
                    true
                )
                .await,
            Err(DeviceError::NotFound)
        );
    }

    /// An account with an enrolled computer, and `code` shown by a waiting
    /// device.
    async fn waiting_pair(store: &DeviceStore) -> (TestKey, TestKey, String) {
        let (a, b) = (TestKey::new(), TestKey::new());
        register(store, "acct", &a, true, Some(store.now()))
            .await
            .unwrap();
        let code = register(store, "acct", &b, false, None)
            .await
            .unwrap()
            .code
            .unwrap();
        (a, b, code)
    }

    #[tokio::test]
    async fn an_expired_request_is_never_approved_by_code_or_id() {
        let store = DeviceStore::in_memory_at(enforcing(), 1_800_000_000);
        let (a, b, code) = waiting_pair(&store).await;
        let found = store.waiting_request("acct", &code).unwrap();
        assert_eq!(found.requested_at, 1_800_000_000);
        assert_eq!(found.expires_at, 1_800_000_000 + CODE_TTL_SECS);
        store.advance_now(CODE_TTL_SECS);
        let before = store.get(&b.id());
        assert_eq!(
            store.waiting_request("acct", &code),
            Err(DeviceError::CodeExpired)
        );
        for decision in [Decision::Approve, Decision::Deny] {
            assert_eq!(
                store
                    .decide("acct", &a.id(), &b.id(), &code, decision, "t")
                    .await,
                Err(DeviceError::CodeExpired)
            );
        }
        assert_eq!(
            store
                .approve("acct", &a.id(), None, Some(&b.id()), true)
                .await,
            Err(DeviceError::CodeExpired)
        );
        assert_eq!(store.get(&b.id()), before, "nothing changed");
    }

    #[tokio::test]
    async fn an_expired_enrollment_that_asks_again_is_decided_like_a_new_device() {
        let store = DeviceStore::in_memory_at(
            DevicePolicy {
                ttl_secs: 1_000,
                ..enforcing()
            },
            1_800_000_000,
        );
        let (a, b, code) = waiting_pair(&store).await;
        store
            .decide("acct", &a.id(), &b.id(), &code, Decision::Approve, "t")
            .await
            .unwrap();
        let now = store.advance_now(1_000);
        register(&store, "acct", &a, true, Some(now)).await.unwrap();
        let code = register(&store, "acct", &b, false, None)
            .await
            .unwrap()
            .code
            .unwrap();
        store
            .decide("acct", &a.id(), &b.id(), &code, Decision::Deny, "t")
            .await
            .unwrap();
        assert_eq!(session(&store, "acct", &b).await, Err(DeviceError::Denied));
        assert_eq!(
            store
                .approve("acct", &a.id(), None, Some(&b.id()), true)
                .await,
            Err(DeviceError::Denied)
        );
    }

    #[tokio::test]
    async fn one_of_two_decisions_made_at_once_wins() {
        let store = DeviceStore::in_memory(enforcing());
        let (a, b, code) = waiting_pair(&store).await;
        let (aid, bid) = (a.id(), b.id());
        let (x, y) = tokio::join!(
            store.decide("acct", &aid, &bid, &code, Decision::Approve, "t"),
            store.decide("acct", &aid, &bid, &code, Decision::Deny, "t"),
        );
        assert!(x.is_ok() != y.is_ok(), "{x:?} {y:?}");
    }

    #[tokio::test]
    async fn a_request_keeps_its_address_only_while_it_waits_and_a_denial_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        let (a, b, _) = waiting_pair(&store).await;
        let ts = now_secs() + 1;
        let (public, id) = (b.public(), b.id());
        let sig = b.sign(&register_message(&id, ts));
        let code = store
            .register(&Registration {
                account: "acct",
                user: "acct",
                public_key: &public,
                ts,
                sig: &sig,
                client_ip: Some("203.0.113.7"),
                ..Registration::default()
            })
            .await
            .unwrap()
            .code
            .unwrap();
        store.flush();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("203.0.113.7"));
        let store = DeviceStore::open(path.clone(), enforcing()).unwrap();
        assert_eq!(
            store
                .waiting_request("acct", &code)
                .unwrap()
                .requested_ip
                .as_deref(),
            Some("203.0.113.7")
        );
        store
            .decide("acct", &a.id(), &id, &code, Decision::Deny, "t")
            .await
            .unwrap();
        store.flush();
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("203.0.113.7"));
        let store = DeviceStore::open(path, enforcing()).unwrap();
        assert!(store.is_denied(&id));
        assert_eq!(session(&store, "acct", &b).await, Err(DeviceError::Denied));
    }

    #[tokio::test]
    async fn the_hourly_sweep_forgets_requests_that_ran_out() {
        let store = DeviceStore::in_memory_at(enforcing(), 1_800_000_000);
        waiting_pair(&store).await;
        store.trim_audit(0);
        assert_eq!(store.state.lock().unwrap().requests.len(), 1);
        store.advance_now(CODE_TTL_SECS);
        store.trim_audit(0);
        assert!(store.state.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn a_fingerprint_is_the_start_of_the_device_id() {
        let key = TestKey::new();
        let shown = fingerprint(&key.public()).unwrap();
        assert_eq!(shown.len(), 19);
        let compact = shown.replace(' ', "").to_lowercase();
        assert!(key.id().starts_with(&format!("dev_{compact}")));
        assert_eq!(fingerprint("pk"), None);
    }
}
