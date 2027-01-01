// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who has reached each account machine, and whose access was taken away
//! (CUA-1416, CUA-1417).
//!
//! A machine mints its own side-channel tickets (the media WebSocket,
//! tunnels, the volume) for the caller of an authorized account request.
//! The relay can't verify them; it forwards them and the machine checks the
//! HMAC and the expiry. That alone let a ticket minted before a revoke
//! outlive the revoke for its whole lifetime, which the client picks (up to
//! a day). So the relay remembers:
//!
//! - **seen**: for each machine, the accounts it authorized there in the
//!   last [`TICKET_HORIZON_MS`], with the role they had. Revokes re-check
//!   exactly these accounts, so a change cuts only the accounts that lost
//!   access, not every client of the machine.
//! - **revoked**: for each machine, the accounts that lost access (or
//!   dropped to a lower role) and when. A ticket names the account it was
//!   minted for (`p`, signed by the machine, so a guest can't change it).
//!   Its use is refused while it may predate the revoke: with the minting
//!   assertion's `iat` in the ticket (`a`), exactly; without it (older
//!   spacesd), until the account has been authorized again at its old role
//!   or the mark outlives every ticket that could predate it.
//!
//! An agent's ticket is minted for `<account>/<agent>`. It is its account's:
//! [`parse_ticket`] takes the two apart, so what is revoked, erased or cut for
//! the account covers its agents. A mark on `<account>/<agent>` itself refuses
//! that agent's tickets only ([`Marks`]).
//!
//! A signed file link (`/files?...&sig=`) names the account it was signed
//! for the same way ([`parse_link`]) and is held to the same marks, and to
//! one more rule: an account the relay has not seen on the machine is
//! refused ([`crate::server::Relay`]'s `link_allowed`).
//!
//! Requests and revokes are ordered by a sequence number, not by the clock,
//! which ties within a millisecond and can step back ([`Stamp`]). The clock
//! only says when: for the horizon, and against a ticket's `iat`.
//!
//! Both are persisted next to the directory so a relay restart can't
//! reopen the hole, and both forget entries after the horizon.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::directory::Role;
use crate::oidc::Identity;
use crate::persist::{Durable, StateFile};
use crate::storage::{store, Storage};

/// Longest a machine-minted ticket can live (spacesd's `MAX_TICKET_TTL`, a
/// day) plus clock slack: no ticket minted before a revoke can still be
/// valid after this.
pub const TICKET_HORIZON_MS: u64 = (24 * 60 * 60 + 10 * 60) * 1000;

/// How often a still-active account's `seen` time is persisted (it is
/// always current in memory).
const SEEN_PERSIST_EVERY_MS: u64 = 60 * 60 * 1000;

/// A role as a rank: more is more access.
pub fn rank(role: Role) -> u8 {
    match role {
        Role::Viewer => 1,
        Role::Shared => 2,
        Role::Owner => 3,
    }
}

fn digest_hex(s: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, s.as_bytes()).as_ref())
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// When a request was authorized or an access revoked
/// ([`Grants::authorize_stamp`], [`Grants::revoke_stamp`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stamp {
    /// The wall clock (ms), never adjusted: it is compared with times taken
    /// elsewhere.
    pub at: u64,
    /// The order: a request is above every revoke that began before it, and
    /// a revoke is at or above every request that began before it.
    pub seq: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// An account the relay authorized on a machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Seen {
    /// Account id (`Identity::account`).
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Role rank when last authorized ([`rank`]).
    pub role: u8,
    /// When last authorized (ms).
    pub at: u64,
    /// [`Stamp::seq`] of that; 0 in a file from before it was kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seq: u64,
}

impl Seen {
    /// Whether this authorization began after the revoke `mark`. The clock
    /// decides only when both are from before [`Stamp::seq`] was kept.
    fn after(&self, mark: &Revoked) -> bool {
        if self.seq == 0 && mark.seq == 0 {
            self.at > mark.at
        } else {
            self.seq > mark.seq
        }
    }

    /// The identity to re-check access with.
    pub fn identity(&self, user: &str) -> Identity {
        Identity {
            user: user.to_owned(),
            account: self.account.clone(),
            email: self.email.clone(),
            name: self.name.clone(),
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        }
    }
}

/// An account's access to a machine was revoked or lowered.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Revoked {
    /// When (ms).
    pub at: u64,
    /// [`Stamp::seq`] of that; 0 in a file from before it was kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seq: u64,
    /// The highest role rank it had before, within the horizon.
    pub role: u8,
}

/// The marks a ticket is held to on one machine ([`Grants::lookup`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    /// The account's own: it holds for all its agents too.
    pub account: Option<Revoked>,
    /// Those of single agents of the account, by agent id.
    pub agents: BTreeMap<String, Revoked>,
}

/// Splits the principal `<account>/<agent>` a machine gives an account's
/// agent. The machine strips `/` from the agent's id, so the last one
/// separates them. A name without an account part is left whole: an empty
/// account would match no mark.
fn split_agent(principal: &str) -> (&str, Option<&str>) {
    match principal.rsplit_once('/') {
        Some((account, agent)) if !account.is_empty() => (account, Some(agent)),
        _ => (principal, None),
    }
}

/// A ticket's claims, read without verifying it (the machine does that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketInfo {
    /// The account it was minted for (`p`, without a `viewer:` prefix and
    /// the agent).
    pub user: String,
    /// The account's agent it was minted for, if it was one.
    pub agent: Option<String>,
    /// The minting call's relay assertion `iat` (seconds), when the
    /// machine records it.
    pub issued: Option<u64>,
    /// The enrolled device whose call minted it, when the machine records it.
    pub device: Option<String>,
}

#[derive(Deserialize)]
struct TicketPayload {
    #[serde(default)]
    p: String,
    #[serde(default)]
    a: Option<u64>,
    /// The enrolled device that minted it.
    #[serde(default)]
    d: Option<String>,
    /// The ticket's scope (`viewer`, `media`, ...), as the machine minted it.
    #[serde(default)]
    s: String,
    /// Expiry, Unix milliseconds.
    #[serde(default)]
    e: u64,
}

/// The longest header ticket the relay forwards (a viewer ticket is a few
/// hundred bytes).
pub const HEADER_TICKET_MAX: usize = 2048;

/// Whether `ticket` is a viewer ticket that has not expired, by its own
/// claims (the relay cannot check the signature: the machine does). A
/// machine's viewer ticket names no machine, so it is not matched to the
/// request's; a ticket of another machine fails its signature there.
pub fn viewer_ticket_live(ticket: &str, now_ms: u64) -> bool {
    use base64::Engine as _;
    if ticket.len() > HEADER_TICKET_MAX {
        return false;
    }
    let mut parts = ticket.split('.');
    let (Some("v1"), Some(body), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(raw) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body) else {
        return false;
    };
    let Ok(p) = serde_json::from_slice::<TicketPayload>(&raw) else {
        return false;
    };
    p.s == "viewer" && p.e > now_ms
}

/// Reads a spacesd ticket (`v1.<base64url JSON>.<sig>`). `None` when it is
/// not one (the machine refuses it anyway).
pub fn parse_ticket(ticket: &str) -> Option<TicketInfo> {
    use base64::Engine as _;
    let mut parts = ticket.split('.');
    let (Some("v1"), Some(body), Some(_sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .ok()?;
    let payload: TicketPayload = serde_json::from_slice(&raw).ok()?;
    let (user, agent) = split_agent(payload.p.strip_prefix("viewer:").unwrap_or(&payload.p));
    Some(TicketInfo {
        user: user.to_owned(),
        agent: agent.map(str::to_owned),
        issued: payload.a,
        device: payload.d.filter(|d| !d.is_empty() && d.len() <= 64),
    })
}

/// The machine route signed file links open
/// (`cua_proto::metadata::FILES_PATH`).
pub const FILES_PATH: &str = "/files";
/// Signed link parameter: the account it was signed for (the assertion's
/// `sub`).
pub const LINK_USER: &str = "by";
/// Signed link parameter: the signing call's relay assertion `iat`.
pub const LINK_ISSUED: &str = "iat";
/// Signed link parameter: the enrolled device whose call signed it.
pub const LINK_DEVICE: &str = "dev";

/// The parameters of a signed link. The relay and the machine both read
/// links with this, so they cannot disagree about what one says: a repeated
/// or undecodable parameter is refused, never resolved to one of its values.
pub fn link_params(query: &str) -> Result<BTreeMap<String, String>, &'static str> {
    let mut found = BTreeMap::new();
    for (k, v) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        let v = String::from_utf8(percent_bytes(v)).map_err(|_| "undecodable parameter")?;
        if found.insert(k.to_owned(), v).is_some() {
            return Err("repeated parameter");
        }
    }
    Ok(found)
}

/// Whom a signed file link was signed for, read without verifying it (the
/// machine checks the signature, which covers these). `forwarded` is the path
/// and query the machine gets. `Ok(None)` when it is not a link to files, or
/// one of the machine's own token, which names no account. A link names the
/// user id alone even when an agent asked for it, so it is not split: a name
/// that is no user id is one the relay never saw, and refused.
pub fn parse_link(forwarded: &str) -> Result<Option<TicketInfo>, &'static str> {
    let (path, query) = forwarded.split_once('?').unwrap_or((forwarded, ""));
    if percent_decode(path).trim_end_matches('/') != FILES_PATH {
        return Ok(None);
    }
    let mut q = link_params(query)?;
    let issued = match q.remove(LINK_ISSUED) {
        Some(iat) => Some(iat.parse().map_err(|_| "invalid iat")?),
        None => None,
    };
    let user = q.remove(LINK_USER).unwrap_or_default();
    let device = q.remove(LINK_DEVICE);
    Ok(
        (!user.is_empty() || device.is_some()).then_some(TicketInfo {
            user,
            agent: None,
            issued,
            device,
        }),
    )
}

/// The header the web viewer sends its ticket in (the machine's
/// `cua_proto::metadata::ENV_AUTHORIZATION`).
pub const VIEWER_TICKET_HEADER: &str = "x-cua-env-authorization";

fn bearer_tickets(headers: &axum::http::HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(VIEWER_TICKET_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| {
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
        })
        .filter(|t| t.starts_with("v1.") && parse_ticket(t).is_some())
}

/// The viewer ticket in `x-cua-env-authorization: Bearer v1.<claims>.<sig>`,
/// if that header holds a ticket (a machine's static token never looks
/// like one). The machine checks its signature, scope and expiry.
pub fn header_ticket_any(headers: &axum::http::HeaderMap) -> Option<String> {
    bearer_tickets(headers).next().map(str::to_owned)
}

/// [`header_ticket_any`] for a relay with phone support on: only a viewer
/// ticket that has not expired and is of a sane size (a machine's static
/// token never looks like one). The machine checks its signature.
pub fn header_ticket(headers: &axum::http::HeaderMap) -> Option<String> {
    bearer_tickets(headers)
        .find(|t| viewer_ticket_live(t, now_ms()))
        .map(str::to_owned)
}

/// Extracts the ticket from a single `Sec-WebSocket-Protocol` token
/// (`cua.ticket.<ticket>` or legacy `rcdp.v2.ticket.<ticket>`), ignoring empty
/// values and tokens containing ASCII whitespace or control characters.
pub fn subprotocol_ticket(protocol: &str) -> Option<&str> {
    let protocol = protocol.trim_matches([' ', '\t']);
    protocol
        .strip_prefix("cua.ticket.")
        .or_else(|| protocol.strip_prefix("rcdp.v2.ticket."))
        .filter(|t| !t.is_empty() && !t.bytes().any(|b| b <= 0x20 || b == 0x7f))
}

/// Every ticket a request carries: [`side_channel_tickets`] and the viewer's
/// `x-cua-env-authorization` bearer.
pub fn tickets_in(uri: &axum::http::Uri, headers: &axum::http::HeaderMap) -> Vec<String> {
    let mut found: Vec<String> = bearer_tickets(headers).map(str::to_owned).collect();
    found.extend(side_channel_tickets(uri, headers));
    found
}

/// The tickets a request carries outside its credential headers, which the
/// machine gets whoever is signed in: the `ticket` query parameter and
/// `cua.ticket.` / legacy `rcdp.v2.ticket.` WebSocket subprotocols.
pub fn side_channel_tickets(uri: &axum::http::Uri, headers: &axum::http::HeaderMap) -> Vec<String> {
    let mut found = Vec::new();
    for pair in uri.query().unwrap_or("").split('&') {
        if let Some(v) = pair.strip_prefix("ticket=") {
            found.push(percent_decode(v));
        }
    }
    for value in headers.get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL) {
        let Ok(value) = value.to_str() else { continue };
        for protocol in value.split(',') {
            if let Some(t) = subprotocol_ticket(protocol) {
                found.push(t.to_owned());
            }
        }
    }
    found
}

fn percent_decode(value: &str) -> String {
    String::from_utf8_lossy(&percent_bytes(value)).into_owned()
}

fn percent_bytes(value: &str) -> Vec<u8> {
    let hex = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    out
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    seen: BTreeMap<String, BTreeMap<String, Seen>>,
    #[serde(default)]
    revoked: BTreeMap<String, BTreeMap<String, Revoked>>,
    /// Accounts erased (account deletion): SHA-256 of the user id -> when
    /// (ms). A ticket or an account token issued for them before that stays
    /// refused until it cannot be valid any more, without keeping the id
    /// itself.
    #[serde(default)]
    erased: BTreeMap<String, u64>,
}

impl State {
    fn prune(&mut self, now: u64) {
        let fresh = |at: u64| now.saturating_sub(at) < TICKET_HORIZON_MS;
        for users in self.seen.values_mut() {
            users.retain(|_, s| fresh(s.at));
        }
        self.seen.retain(|_, users| !users.is_empty());
        for users in self.revoked.values_mut() {
            users.retain(|_, r| fresh(r.at));
        }
        self.revoked.retain(|_, users| !users.is_empty());
        self.erased.retain(|_, at| fresh(*at));
    }
}

/// The latest [`Stamp::seq`] handed out to requests and to revokes.
#[derive(Default)]
struct Stamps {
    authorized: u64,
    revoked: u64,
}

impl Stamps {
    /// Continues above everything in `state`, so a request after a restart
    /// is later than every revoke from before it.
    fn resume(state: &State) -> Self {
        let seen = state.seen.values().flat_map(|u| u.values()).map(|s| s.seq);
        let revoked = state.revoked.values().flat_map(|u| u.values());
        let last = seen.chain(revoked.map(|r| r.seq)).max().unwrap_or(0);
        Self {
            authorized: last,
            revoked: last,
        }
    }

    fn authorize(&mut self) -> u64 {
        let seq = self.revoked.saturating_add(1);
        self.authorized = self.authorized.max(seq);
        seq
    }

    /// At least 1: 0 is kept for marks from before there was a sequence.
    fn revoke(&mut self) -> u64 {
        self.revoked = self.authorized.max(self.revoked).max(1);
        self.revoked
    }
}

/// The store (see the module docs).
#[derive(Default)]
pub struct Grants {
    /// The grants file, written off the request path.
    file: StateFile,
    state: Mutex<State>,
    stamps: Mutex<Stamps>,
    /// Where write failures are counted and reported.
    storage: Arc<Storage>,
}

impl Grants {
    /// An in-memory store.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads (or starts) the store persisted at `path`.
    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        Self::open_with(path, Arc::default())
    }

    /// [`Grants::open`], reporting writes to `storage`.
    pub fn open_with(path: PathBuf, storage: Arc<Storage>) -> std::io::Result<Self> {
        crate::assertion::remove_stale_temps(&path)?;
        let mut state = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e),
        };
        let stamps = Stamps::resume(&state);
        state.prune(now_ms());
        Ok(Self {
            file: StateFile::new(Some(path), store::GRANTS, storage.clone()),
            state: Mutex::new(state),
            stamps: Mutex::new(stamps),
            storage,
        })
    }

    /// The stamp of a request about to be authorized. Take it before
    /// reading the caller's role: a revoke that starts later is ordered at
    /// or after it, one that started earlier is ordered before it.
    pub fn authorize_stamp(&self) -> Stamp {
        let seq = self.stamps.lock().expect("stamps").authorize();
        Stamp { at: now_ms(), seq }
    }

    /// The stamp of a revoke. Take it after the change of access is in the
    /// directory: a request stamped later reads the new access.
    pub fn revoke_stamp(&self) -> Stamp {
        let seq = self.stamps.lock().expect("stamps").revoke();
        Stamp { at: now_ms(), seq }
    }

    /// Whether the grants file is writable: no write failed lately without
    /// a successful one since (true in memory).
    pub fn writes_ok(&self) -> bool {
        self.storage.store_ok(store::GRANTS)
    }

    /// Queues the grants file's new content (compact JSON, streamed by the
    /// writer thread to a temp file that replaces it); never blocks on the
    /// disk. A failed write is counted and logged (store `grants` on
    /// `/readyz` and `/metrics`, `state persist failed`) and retried with
    /// the next change. Nothing is rolled back: a revoke mark is enforced
    /// from memory either way (dropping it would let the old tickets
    /// through again); what a failed write risks is only that a restart
    /// before the next successful one forgets it.
    /// Waits until every change so far is written (tests).
    #[cfg(test)]
    fn flush(&self) {
        assert!(self.file.flush_blocking(std::time::Duration::from_secs(10)));
    }

    fn persist(&self, state: &State) -> Durable {
        if !self.file.is_persisted() {
            return Durable::ready();
        }
        let snapshot = state.clone();
        self.file.replace(move |out| {
            serde_json::to_writer(&mut *out, &snapshot).map_err(std::io::Error::other)
        })
    }

    /// Emails the seen rows hold for `account`.
    pub fn emails_of(&self, account: &str) -> Vec<String> {
        let state = self.state.lock().expect("grants");
        state
            .seen
            .values()
            .flat_map(|m| m.iter())
            .filter(|(u, s)| *u == account || s.account == account)
            .filter_map(|(_, s)| s.email.clone())
            .collect()
    }

    /// Account deletion: forgets every row about `account` (its user id,
    /// or any of `emails`): who it reached on any machine (rows on other
    /// people's machines carrying its email or name included) and its
    /// revoke marks. Always leaves a PII-free mark (a hash, for the ticket
    /// horizon), so tickets minted for it and account tokens issued to it
    /// before now stay refused. Returns
    /// the rows removed. The file is rewritten every call, so a retry after
    /// a failed write finishes the job.
    pub async fn erase_account(&self, account: &str, emails: &[String]) -> std::io::Result<usize> {
        let (written, rows) = {
            let mut state = self.state.lock().expect("grants");
            let mut rows = 0;
            let mut users: BTreeSet<String> = BTreeSet::from([account.to_owned()]);
            for machine in state.seen.values_mut() {
                machine.retain(|user, s| {
                    let mine = user == account
                        || s.account == account
                        || s.email
                            .as_deref()
                            .is_some_and(|e| emails.iter().any(|m| m.eq_ignore_ascii_case(e)));
                    if mine {
                        users.insert(user.clone());
                        rows += 1;
                    }
                    !mine
                });
            }
            for machine in state.revoked.values_mut() {
                machine.retain(|user, _| {
                    let mine = user == account || users.contains(user);
                    rows += usize::from(mine);
                    !mine
                });
            }
            state.seen.retain(|_, u| !u.is_empty());
            state.revoked.retain(|_, u| !u.is_empty());
            let at = now_ms();
            for user in &users {
                state.erased.insert(digest_hex(user), at);
            }
            state.prune(at);
            (self.persist(&state), rows)
        };
        written.await?;
        Ok(rows)
    }

    /// Whether `user` was erased (account deletion) after `issued` (the
    /// seconds a ticket was minted or an account token issued at; unknown:
    /// assume before).
    pub fn erased_since(&self, user: &str, issued: Option<u64>) -> bool {
        let state = self.state.lock().expect("grants");
        if state.erased.is_empty() {
            return false;
        }
        state
            .erased
            .get(&digest_hex(user))
            .is_some_and(|at| issued.is_none_or(|iat| iat.saturating_mul(1000) <= *at))
    }

    /// Records that `who` was authorized on `machine` as `role`; `stamp`
    /// ([`Grants::authorize_stamp`]) is taken before the role was computed,
    /// so a revoke that races the request still counts as later.
    pub fn record(&self, machine: &str, who: &Identity, role: Role, stamp: Stamp) {
        let mut state = self.state.lock().expect("grants");
        let users = state.seen.entry(machine.to_owned()).or_default();
        let next = Seen {
            account: who.account.clone(),
            email: who.email.clone(),
            name: who.name.clone(),
            role: rank(role),
            at: stamp.at,
            seq: stamp.seq,
        };
        let old = users.get(&who.user).cloned();
        let changed = match &old {
            None => true,
            Some(old) => {
                old.role != next.role
                    || old.email != next.email
                    || old.account != next.account
                    || next.at.saturating_sub(old.at) > SEEN_PERSIST_EVERY_MS
            }
        };
        // The first authorization after a revoke mark is what lets an older
        // spacesd's tickets through again: keep it across a restart.
        let first_since_mark = state
            .revoked
            .get(machine)
            .and_then(|r| r.get(&who.user))
            .is_some_and(|mark| old.as_ref().is_none_or(|o| !o.after(mark)));
        let users = state.seen.entry(machine.to_owned()).or_default();
        users.insert(who.user.clone(), next);
        if changed || first_since_mark || !self.file.last_ok() {
            state.prune(now_ms());
            self.persist(&state).detach();
        }
    }

    /// The accounts seen on `machine`.
    pub fn seen_on(&self, machine: &str) -> Vec<(String, Seen)> {
        let state = self.state.lock().expect("grants");
        state
            .seen
            .get(machine)
            .map(|users| users.iter().map(|(u, s)| (u.clone(), s.clone())).collect())
            .unwrap_or_default()
    }

    /// Machines with any seen account.
    pub fn machines(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("grants")
            .seen
            .keys()
            .cloned()
            .collect()
    }

    /// `user` on `machine`: as last seen, and the revoke marks of it and of
    /// its agents.
    pub fn lookup(&self, machine: &str, user: &str) -> (Option<Seen>, Marks) {
        let state = self.state.lock().expect("grants");
        let seen = state.seen.get(machine).and_then(|u| u.get(user)).cloned();
        let Some(revoked) = state.revoked.get(machine) else {
            return (seen, Marks::default());
        };
        let prefix = format!("{user}/");
        let agents = revoked
            .range(prefix.clone()..)
            .map_while(|(name, mark)| Some((name.strip_prefix(&prefix)?, mark)))
            .filter(|(agent, _)| !agent.contains('/'))
            .map(|(agent, mark)| (agent.to_owned(), *mark))
            .collect();
        let account = revoked.get(user).copied();
        (seen, Marks { account, agents })
    }

    /// Updates `user`'s role rank on `machine` (it was raised).
    pub fn set_role(&self, machine: &str, user: &str, role: u8) {
        let mut state = self.state.lock().expect("grants");
        if let Some(s) = state.seen.get_mut(machine).and_then(|u| u.get_mut(user)) {
            s.role = role;
            self.persist(&state).detach();
        }
    }

    /// Whether `user`'s access to `machine` was revoked at or after `stamp`
    /// ([`Grants::authorize_stamp`]).
    pub fn revoked_since(&self, machine: &str, user: &str, stamp: Stamp) -> bool {
        self.state
            .lock()
            .expect("grants")
            .revoked
            .get(machine)
            .and_then(|u| u.get(user))
            .is_some_and(|mark| mark.seq >= stamp.seq)
    }

    /// Marks `user`'s access to `machine` as revoked (or lowered to `now`)
    /// at `stamp` ([`Grants::revoke_stamp`]). Tickets it holds that may
    /// predate this are refused.
    pub fn revoke(&self, machine: &str, user: &str, before: u8, now: Option<u8>, stamp: Stamp) {
        let mut state = self.state.lock().expect("grants");
        let mark = state
            .revoked
            .entry(machine.to_owned())
            .or_default()
            .entry(user.to_owned())
            .or_insert(Revoked {
                at: stamp.at,
                seq: stamp.seq,
                role: before,
            });
        mark.at = mark.at.max(stamp.at);
        mark.seq = mark.seq.max(stamp.seq);
        mark.role = mark.role.max(before);
        if let Some(users) = state.seen.get_mut(machine) {
            match now {
                Some(rank) => {
                    if let Some(s) = users.get_mut(user) {
                        s.role = rank;
                    }
                }
                None => {
                    users.remove(user);
                }
            }
        }
        state.prune(now_ms());
        self.persist(&state).detach();
    }
}

/// Why a ticket is refused.
pub const TICKET_REVOKED: &str =
    "your access to this machine changed after this ticket was issued; reconnect to get a new one";

/// Why a signed file link is refused.
pub const LINK_REVOKED: &str =
    "the access this link was signed with has changed; ask for a new link";

/// Whether a ticket for an account with the marks `revoked` may be used,
/// given how it was last seen and its role now (`None`: no access). An
/// agent's ticket must pass both its account's mark and its own.
pub fn ticket_allowed(
    ticket: &TicketInfo,
    seen: Option<&Seen>,
    revoked: Marks,
    role_now: Option<u8>,
) -> bool {
    let own = ticket.agent.as_ref().and_then(|a| revoked.agents.get(a));
    // The account coming back says nothing about the agent, so without a mint
    // time its ticket stays refused as long as the mark is kept.
    if own.is_some_and(|mark| {
        ticket
            .issued
            .is_none_or(|iat| iat.saturating_mul(1000) <= mark.at)
    }) {
        return false;
    }
    let Some(mark) = revoked.account else {
        return true;
    };
    match ticket.issued {
        // Minted from an assertion issued after the revoke (relay clock).
        Some(iat) => iat.saturating_mul(1000) > mark.at,
        // Older spacesd: no mint time. Allowed only once the account was
        // authorized again since, at no lower a role than it lost.
        None => seen.is_some_and(|s| s.after(&mark)) && role_now.is_some_and(|r| r >= mark.role),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(p: &str, a: Option<u64>) -> String {
        use base64::Engine as _;
        let mut payload = serde_json::json!({"s": "media", "r": "m1", "p": p, "e": 1, "n": "x"});
        if let Some(a) = a {
            payload["a"] = a.into();
        }
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        format!("v1.{body}.sig")
    }

    fn who(user: &str) -> Identity {
        Identity {
            user: user.into(),
            account: user.into(),
            email: Some(format!("{user}@example.com")),
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        }
    }

    fn stamp(at: u64, seq: u64) -> Stamp {
        Stamp { at, seq }
    }

    /// A ticket of `bob`'s minted at `issued` (seconds; older spacesd: not
    /// recorded).
    fn bobs(issued: Option<u64>) -> TicketInfo {
        TicketInfo {
            user: "bob".into(),
            agent: None,
            issued,
            device: None,
        }
    }

    #[test]
    fn parses_the_principal_and_mint_time() {
        let t = parse_ticket(&ticket("bob", None)).unwrap();
        assert_eq!(t.user, "bob");
        assert_eq!(t.issued, None);
        let t = parse_ticket(&ticket("viewer:bob", Some(42))).unwrap();
        assert_eq!(t.user, "bob");
        assert_eq!(t.issued, Some(42));
        assert!(parse_ticket("t0").is_none());
        assert!(parse_ticket("v1.!!.x").is_none());
    }

    #[test]
    fn an_agents_ticket_names_its_account_and_the_agent() {
        for (p, user, agent) in [
            ("bob/agent:x", "bob", Some("agent:x")),
            ("viewer:bob/agent:x", "bob", Some("agent:x")),
            // The agent's id never holds a slash; the account's might.
            ("org/bob/agent:x", "org/bob", Some("agent:x")),
            ("bob/", "bob", Some("")),
            ("bob", "bob", None),
            // Never an empty account, which no mark would match.
            ("/agent:x", "/agent:x", None),
            ("", "", None),
        ] {
            let t = parse_ticket(&ticket(p, None)).unwrap();
            assert_eq!((t.user.as_str(), t.agent.as_deref()), (user, agent), "{p}");
        }
    }

    /// Whether a ticket for principal `p` works on `m`, the way the relay
    /// asks; the account's role is `role`.
    fn passes(g: &Grants, p: &str, issued: Option<u64>, role: Option<u8>) -> bool {
        let t = parse_ticket(&ticket(p, issued)).unwrap();
        let (seen, marks) = g.lookup("m", &t.user);
        ticket_allowed(&t, seen.as_ref(), marks, role)
    }

    #[test]
    fn revoking_an_account_refuses_its_agents_tickets() {
        let t = now_ms();
        let (before, after) = (Some(t / 1000), Some(t / 1000 + 3));
        let g = Grants::in_memory();
        for user in ["bob", "bobby"] {
            g.record("m", &who(user), Role::Shared, stamp(t, 1));
        }
        for p in ["bob/a1", "viewer:bob/a1"] {
            assert!(passes(&g, p, None, Some(2)), "{p}");
            assert!(passes(&g, p, before, Some(2)), "{p}");
        }
        g.revoke("m", "bob", 2, None, stamp(t + 2_000, 1));
        for p in ["bob", "bob/a1", "viewer:bob/a1", "bob/a2", "bob/"] {
            assert!(!passes(&g, p, None, None), "{p}");
            assert!(!passes(&g, p, before, None), "{p}");
            assert!(passes(&g, p, after, Some(2)), "minted since: {p}");
        }
        for p in ["bobby", "bobby/a1"] {
            assert!(passes(&g, p, before, Some(2)), "another account: {p}");
        }
        // Back at a lower role: an agent's ticket from before needs the old one.
        g.record("m", &who("bob"), Role::Viewer, stamp(t + 3_000, 2));
        assert!(!passes(&g, "bob/a1", None, Some(1)));
        g.record("m", &who("bob"), Role::Shared, stamp(t + 4_000, 2));
        assert!(passes(&g, "bob/a1", None, Some(2)));
    }

    #[test]
    fn revoking_one_agent_refuses_that_agents_tickets_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let t = now_ms();
        let (before, after) = (Some(t / 1000), Some(t / 1000 + 3));
        let g = Grants::open(path.clone()).unwrap();
        g.record("m", &who("bob"), Role::Shared, stamp(t, 1));
        g.revoke("m", "bob/a1", 2, None, stamp(t + 2_000, 1));
        assert!(g.lookup("m", "bob").0.is_some(), "the account stays");
        // The account being authorized again does not bring the agent back.
        g.record("m", &who("bob"), Role::Shared, stamp(t + 3_000, 2));
        g.flush();
        for g in [g, Grants::open(path).unwrap()] {
            for p in ["bob/a1", "viewer:bob/a1"] {
                assert!(!passes(&g, p, None, Some(2)), "{p}");
                assert!(!passes(&g, p, before, Some(2)), "{p}");
                assert!(passes(&g, p, after, Some(2)), "minted since: {p}");
            }
            for p in ["bob", "bob/a2", "bob/a11", "bobby/a1"] {
                assert!(passes(&g, p, None, Some(2)), "{p}");
                assert!(passes(&g, p, before, Some(2)), "{p}");
            }
        }
    }

    #[test]
    fn an_agents_ticket_must_pass_both_marks() {
        let t = now_ms();
        let between = Some(t / 1000 + 10);
        for (account_at, agent_at) in [(t, t + 20_000), (t + 20_000, t)] {
            let g = Grants::in_memory();
            g.revoke("m", "bob", 2, None, stamp(account_at, 1));
            g.revoke("m", "bob/a1", 2, None, stamp(agent_at, 1));
            assert!(!passes(&g, "bob/a1", between, Some(2)));
            assert!(passes(&g, "bob/a1", Some(t / 1000 + 21), Some(2)));
        }
    }

    #[test]
    fn an_account_id_with_a_slash_is_still_held_to_its_mark() {
        let t = now_ms();
        let g = Grants::in_memory();
        g.record("m", &who("org/bob"), Role::Shared, stamp(t, 1));
        g.revoke("m", "org/bob", 2, None, stamp(t + 2_000, 1));
        for p in ["org/bob", "org/bob/a1"] {
            assert!(!passes(&g, p, None, None), "{p}");
            assert!(!passes(&g, p, Some(t / 1000), None), "{p}");
        }
        assert!(passes(&g, "org", Some(t / 1000), Some(2)));
    }

    #[tokio::test]
    async fn erasing_an_account_refuses_its_agents_tickets() {
        let g = Grants::in_memory();
        g.erase_account("bob", &[]).await.unwrap();
        let old = Some(now_ms() / 1000 - 1);
        for p in ["bob", "bob/a1", "viewer:bob/a1"] {
            for issued in [None, old] {
                let t = parse_ticket(&ticket(p, issued)).unwrap();
                assert!(g.erased_since(&t.user, t.issued), "{p}");
            }
        }
        let t = parse_ticket(&ticket("bobby/a1", old)).unwrap();
        assert!(!g.erased_since(&t.user, t.issued));
    }

    #[test]
    fn a_signed_link_names_its_account_and_is_read_one_way_only() {
        let link = parse_link;
        assert_eq!(
            link("/files?path=%2Fa&method=GET&exp=1&by=bob&iat=42&dev=d1&sig=x"),
            Ok(Some(TicketInfo {
                user: "bob".into(),
                agent: None,
                issued: Some(42),
                device: Some("d1".into()),
            }))
        );
        // A link of the machine's own token names no account.
        assert_eq!(link("/files?path=%2Fa&method=GET&exp=1&sig=x"), Ok(None));
        // The whole name counts: links are never signed for an agent.
        let named = link("/files?by=bob%2Fa1&sig=x").unwrap().unwrap();
        assert_eq!((named.user.as_str(), named.agent), ("bob/a1", None));
        // Other routes keep their own parameters.
        assert_eq!(link("/app?by=x&by=y&sig=x"), Ok(None));
        // The path is recognized however it is written.
        for path in ["/files/", "/%66iles"] {
            assert_eq!(
                link(&format!("{path}?by=bob&sig=x")).unwrap().unwrap().user,
                "bob"
            );
        }
        // Nothing with two readings.
        for q in [
            "by=ada&by=bob&sig=x",
            "by=bob&iat=1&iat=9&sig=x",
            "by=bob&iat=soon&sig=x",
            "by=%FF&sig=x",
        ] {
            assert!(link(&format!("/files?{q}")).is_err(), "{q}");
        }
    }

    #[test]
    fn finds_tickets_in_the_query_and_subprotocols() {
        let uri: axum::http::Uri = "/media?x=1&ticket=v1.a%2Eb.c".parse().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::SEC_WEBSOCKET_PROTOCOL,
            "cua.media.v1, cua.ticket.v1.d.e".parse().unwrap(),
        );
        headers.append(
            axum::http::header::SEC_WEBSOCKET_PROTOCOL,
            "rcdp.v2.ticket.v1.f.g".parse().unwrap(),
        );
        assert_eq!(
            tickets_in(&uri, &headers),
            vec!["v1.a.b.c", "v1.d.e", "v1.f.g"]
        );
        assert_eq!(subprotocol_ticket("cua.live.v1"), None);
        assert_eq!(subprotocol_ticket("cua.ticket."), None);
        assert_eq!(subprotocol_ticket("cua.ticket.   "), None);
        assert_eq!(subprotocol_ticket("rcdp.v2.ticket."), None);
        assert_eq!(subprotocol_ticket("x-cua.ticket.v1.a.b"), None);
        assert_eq!(subprotocol_ticket("cua.ticket.v1.a.b"), Some("v1.a.b"));
        assert_eq!(subprotocol_ticket("  cua.ticket.v1.a.b  "), Some("v1.a.b"));
        assert_eq!(
            subprotocol_ticket("\trcdp.v2.ticket.v1.a.b\t"),
            Some("v1.a.b")
        );
        for bad in [
            "cua.ticket. v1.a.b",
            "cua.ticket.v1.a b",
            "cua.ticket.v1.a\tb",
            "cua.ticket.v1.a\nb",
            "cua.ticket.v1.a\rb",
            "cua.ticket.v1.a.b\r\n",
            "\ncua.ticket.v1.a.b",
            "cua.ticket.v1.a\x00b",
            "cua.ticket.v1.a\x1fb",
            "cua.ticket.v1.a\x7fb",
            "rcdp.v2.ticket.v1.a b",
            "rcdp.v2.ticket.v1.a\x7f",
        ] {
            assert_eq!(subprotocol_ticket(bad), None, "{bad:?}");
        }
        // Multiple x-cua-env-authorization bearer tickets are all collected.
        let t1 = ticket("ada", Some(1));
        let t2 = ticket("bob", Some(2));
        let mut multi = axum::http::HeaderMap::new();
        multi.append(
            VIEWER_TICKET_HEADER,
            format!("Bearer {t1}").parse().unwrap(),
        );
        multi.append(
            VIEWER_TICKET_HEADER,
            format!("Bearer {t2}").parse().unwrap(),
        );
        assert_eq!(tickets_in(&"/media".parse().unwrap(), &multi), vec![t1, t2]);
    }

    #[test]
    fn stamps_order_requests_and_revokes() {
        let mut stamps = Stamps::default();
        let before = stamps.authorize();
        let revoke = stamps.revoke();
        assert!(revoke >= before, "a request it raced counts as earlier");
        let after = stamps.authorize();
        assert!(after > revoke, "a request after it is not refused by it");
        let again = stamps.revoke();
        assert!(again >= after);
        assert!(stamps.authorize() > again);
        // Never 0, which stands for a mark from before the sequence.
        assert!(Stamps::default().revoke() > 0);
        let mut last = Stamps {
            authorized: u64::MAX,
            revoked: u64::MAX,
        };
        assert_eq!(last.authorize(), u64::MAX, "no overflow");
    }

    #[test]
    fn a_request_right_after_a_revoke_passes_and_a_racing_one_does_not() {
        let g = Grants::in_memory();
        for _ in 0..1_000 {
            let racing = g.authorize_stamp();
            g.revoke("m", "bob", 2, Some(1), g.revoke_stamp());
            let later = g.authorize_stamp();
            assert!(g.revoked_since("m", "bob", racing));
            assert!(!g.revoked_since("m", "bob", later));
        }
    }

    #[test]
    fn many_revokes_never_push_the_time_ahead_of_the_clock() {
        let g = Grants::in_memory();
        for _ in 0..10_000 {
            let request = g.authorize_stamp();
            assert!(request.at <= now_ms());
            let revoke = g.revoke_stamp();
            assert!(revoke.at <= now_ms());
            g.revoke("m", "bob", 2, Some(1), revoke);
        }
        let now = now_ms();
        let (_, mark) = g.lookup("m", "bob");
        assert!(mark.account.unwrap().at <= now);
        // `iat` is in whole seconds: the first one after the revoke passes.
        assert!(ticket_allowed(
            &bobs(Some(now / 1000 + 1)),
            None,
            mark,
            Some(1)
        ));
    }

    #[test]
    fn a_restart_keeps_the_order_even_when_the_clock_steps_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let g = Grants::open(path.clone()).unwrap();
        // The clock was an hour ahead when these were written.
        let ahead = now_ms() + 60 * 60 * 1000;
        g.record("m", &who("ada"), Role::Shared, stamp(ahead, 7_001));
        g.revoke("m", "bob", 2, Some(1), stamp(ahead, 7_000));
        g.flush();

        let g = Grants::open(path).unwrap();
        let mark = g.lookup("m", "bob").1.account.unwrap();
        assert_eq!((mark.at, mark.seq), (ahead, 7_000));
        let request = g.authorize_stamp();
        assert!(request.at < mark.at);
        assert!(request.seq > 7_001, "above seen rows and marks alike");
        assert!(!g.revoked_since("m", "bob", request));
        g.record("m", &who("bob"), Role::Shared, request);
        let (seen, mark) = g.lookup("m", "bob");
        assert!(ticket_allowed(&bobs(None), seen.as_ref(), mark, Some(2)));
        // A revoke racing that request still refuses it, and its tickets.
        g.revoke("m", "bob", 2, Some(2), g.revoke_stamp());
        assert!(g.revoked_since("m", "bob", request));
        let (seen, mark) = g.lookup("m", "bob");
        assert!(!ticket_allowed(&bobs(None), seen.as_ref(), mark, Some(2)));
    }

    #[test]
    fn a_file_from_before_the_sequence_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let t = now_ms();
        let ahead = t + 60 * 60 * 1000;
        let row = |at: u64| serde_json::json!({"account": "x", "role": 2, "at": at});
        let mark = |at: u64| serde_json::json!({"at": at, "role": 2});
        let file = serde_json::json!({
            "seen": {"m": {"since": row(t - 1), "tie": row(t - 2), "bob": row(t - 3)}},
            "revoked": {"m": {"since": mark(t - 2), "tie": mark(t - 2), "bob": mark(ahead)}},
        });
        std::fs::write(&path, file.to_string()).unwrap();
        let g = Grants::open(path.clone()).unwrap();
        let allowed = |g: &Grants, user: &str| {
            let (seen, mark) = g.lookup("m", user);
            ticket_allowed(&bobs(None), seen.as_ref(), mark, Some(2))
        };
        // Both sides from before: the times decide, as they did.
        assert!(allowed(&g, "since"));
        assert!(!allowed(&g, "tie"));
        assert!(!allowed(&g, "bob"));
        // A request now is after the old mark, whatever the clock says.
        let request = g.authorize_stamp();
        assert!(request.at < ahead);
        assert!(!g.revoked_since("m", "bob", request));
        g.record("m", &who("bob"), Role::Shared, request);
        assert!(allowed(&g, "bob"));
        // Saved, as the first one since the mark.
        g.flush();
        assert!(allowed(&Grants::open(path.clone()).unwrap(), "bob"));

        // A revoke now is after an old row, even one from a clock ahead and
        // before any request.
        let file = serde_json::json!({"seen": {"m": {"bob": row(ahead)}}});
        std::fs::write(&path, file.to_string()).unwrap();
        let g = Grants::open(path).unwrap();
        assert!(allowed(&g, "bob"));
        g.revoke("m", "bob", 2, Some(2), g.revoke_stamp());
        assert!(!allowed(&g, "bob"));
        assert!(!g.revoked_since("m", "bob", g.authorize_stamp()));
    }

    #[test]
    fn a_ticket_from_before_a_revoke_is_refused() {
        let t = now_ms();
        let g = Grants::in_memory();
        g.record("m", &who("bob"), Role::Shared, stamp(t + 1_000, 1));
        let (seen, mark) = g.lookup("m", "bob");
        let legacy = TicketInfo {
            user: "bob".into(),
            agent: None,
            issued: None,
            device: None,
        };
        assert!(ticket_allowed(&legacy, seen.as_ref(), mark, Some(2)));
        g.revoke("m", "bob", 2, None, stamp(t + 2_000, 1));
        let (seen, mark) = g.lookup("m", "bob");
        assert!(seen.is_none(), "forgotten as a user of the machine");
        assert!(!ticket_allowed(&legacy, seen.as_ref(), mark.clone(), None));
        // With the mint time: before the revoke refused, after allowed.
        let old = TicketInfo {
            user: "bob".into(),
            agent: None,
            issued: Some(t / 1000),
            device: None,
        };
        let new = TicketInfo {
            user: "bob".into(),
            agent: None,
            issued: Some(t / 1000 + 3),
            device: None,
        };
        assert!(!ticket_allowed(&old, None, mark.clone(), Some(2)));
        assert!(ticket_allowed(&new, None, mark, Some(2)));
    }

    #[test]
    fn a_legacy_ticket_needs_the_old_role_back() {
        let t = now_ms();
        let g = Grants::in_memory();
        g.record("m", &who("bob"), Role::Shared, stamp(t + 1_000, 1));
        // Editor lowered to viewer.
        g.revoke("m", "bob", 2, Some(1), stamp(t + 2_000, 1));
        let legacy = TicketInfo {
            user: "bob".into(),
            agent: None,
            issued: None,
            device: None,
        };
        g.record("m", &who("bob"), Role::Viewer, stamp(t + 3_000, 2));
        let (seen, mark) = g.lookup("m", "bob");
        assert!(
            !ticket_allowed(&legacy, seen.as_ref(), mark, Some(1)),
            "an editor-era ticket must not work for a viewer"
        );
        // Made an editor again and authorized since: allowed.
        g.record("m", &who("bob"), Role::Shared, stamp(t + 4_000, 2));
        let (seen, mark) = g.lookup("m", "bob");
        assert!(ticket_allowed(&legacy, seen.as_ref(), mark, Some(2)));
    }

    #[test]
    fn persists_and_forgets_after_the_horizon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let g = Grants::open(path.clone()).unwrap();
        let now = now_ms();
        g.record("m", &who("bob"), Role::Shared, stamp(now, 1));
        g.revoke("m", "bob", 2, None, stamp(now, 1));
        g.record(
            "m",
            &who("old"),
            Role::Viewer,
            stamp(now - TICKET_HORIZON_MS - 1, 1),
        );
        g.flush();
        let g = Grants::open(path).unwrap();
        assert!(
            g.lookup("m", "bob").1.account.is_some(),
            "revoke survives a restart"
        );
        assert!(g.lookup("m", "old").0.is_none(), "stale entry pruned");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_is_loud_keeps_the_revoke_and_is_retried() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let storage = Arc::new(Storage::new(Some(state.clone()), Default::default()));
        let path = state.join("relay.grants.json");
        let g = Grants::open_with(path.clone(), storage.clone()).unwrap();
        let now = now_ms();
        g.record("m", &who("bob"), Role::Shared, stamp(now, 1));
        g.flush();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains('\n'), "compact JSON: {raw}");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        g.revoke("m", "bob", 2, None, stamp(now + 1, 1));
        g.flush();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The revoke holds in memory either way.
        assert!(g.revoked_since("m", "bob", stamp(now + 1, 1)));
        // Root ignores directory permissions; nothing more to check then.
        if storage.failures(store::GRANTS) > 0 {
            assert!(!g.writes_ok());
            let (ready, body) = storage.report();
            assert!(!ready);
            assert_eq!(body["failing"], serde_json::json!(["grants"]));
            assert!(
                Grants::open(path.clone())
                    .unwrap()
                    .lookup("m", "bob")
                    .1
                    .account
                    .is_none(),
                "not on disk yet"
            );
            // The next authorization of anyone, even one that would not
            // write on its own, saves the mark.
            g.record("m", &who("carol"), Role::Shared, stamp(now + 2, 2));
            g.record("m", &who("carol"), Role::Shared, stamp(now + 3, 2));
        }
        g.flush();
        assert!(g.writes_ok());
        assert!(
            Grants::open(path)
                .unwrap()
                .lookup("m", "bob")
                .1
                .account
                .is_some(),
            "the revoke reached the disk"
        );
    }
}
