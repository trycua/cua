// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pending deletions: the Spaces of a removed computer that its owner asked
//! to delete (`DELETE /v1/machines/{id}?spaces=delete`, see [`crate::api`]).
//!
//! A computer can be removed while it is offline, so the relay cannot
//! delete its Spaces on it. The relay forgets their records at once (they
//! leave every list), and keeps a pending-deletion record per computer and
//! owner (a removed computer's id may be registered by another account):
//! the Spaces' ids and names, who asked, and the computer's token hash at
//! that moment. The computer (its cua-spacesd) reads the record whenever it
//! dials the relay, deletes each listed Space through its cua daemon, and
//! acks each one; the last ack clears the record.
//!
//! - `GET /v1/machines/{id}/pending-deletions`: `{computer, spaces: [{id,
//!   name}], requested_at, expires_at}` (an empty `spaces` when nothing is
//!   pending).
//! - `POST /v1/machines/{id}/pending-deletions/{space}/ack`: `204`;
//!   idempotent (a Space that is not pending is already done).
//!
//! Only that computer's machine token may call them: the token it had when
//! it was removed (the record keeps its hash), or the one it got when it was
//! added again with the same id. Either way it reads and acks only the
//! record of the account the token is for. Another computer's token gets
//! `403`, an account token `403`, an unknown token `401`.
//!
//! Deleted means deleted: adding the computer again keeps the record, and
//! registering a pending Space id again is refused (`410`).
//!
//! A record expires [`TTL_SECS`] (90 days) after the request: a computer
//! that never comes back must not pin it forever. It persists in
//! `<state>.pending-deletions.json` (atomic replace, private file mode) and
//! is erased with the account ([`crate::account_erase`]).

// Handlers short-circuit with ready-made responses.
#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::error;
use crate::assertion::{now_secs, remove_stale_temps};
use crate::directory::{hash_token, MACHINE_TOKEN_PREFIX};
use crate::erasure::{Erased, Holds, ERASED};
use crate::persist::{Durable, Pending, StateFile};
use crate::server::{bearer, Relay};
use crate::storage::{store, Storage};

/// How long a pending-deletion record lives: 90 days.
pub const TTL_SECS: u64 = 90 * 86_400;

/// One Space to delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSpace {
    /// Its relay machine id (what the computer's daemon knows it by).
    pub id: String,
    /// Its name when it was deleted (for people and logs).
    #[serde(default)]
    pub name: String,
}

/// A removed computer's Spaces to delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    /// The owning account.
    pub owner: String,
    /// SHA-256 (hex) of the computer's machine token when it was removed.
    pub token_sha256: String,
    /// Who asked (the device or account that removed it), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
    /// Unix seconds of the (latest) request.
    pub requested_at: u64,
    /// What is left to delete.
    pub spaces: Vec<PendingSpace>,
}

impl Tombstone {
    fn expired(&self, now: u64) -> bool {
        now >= self.requested_at.saturating_add(TTL_SECS)
    }
}

/// A record's key: the computer's id and the account that owned it.
type Key = (String, String);

type Tombstones = BTreeMap<Key, Tombstone>;

fn key(computer: &str, owner: &str) -> Key {
    (computer.to_owned(), owner.to_owned())
}

/// Every computer's pending deletions, persisted as JSON (atomic replace)
/// when a file is configured: an object of records by computer id. A second
/// owner's record of the same id is under `<computer>/<owner>` (an id never
/// has a `/`; the record itself names its owner).
#[derive(Debug, Default)]
pub struct PendingDeletions {
    file: StateFile,
    computers: Mutex<Tombstones>,
}

impl PendingDeletions {
    /// In memory only.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads (or starts) the store persisted at `path`, reporting writes to
    /// `storage`. Expired records are dropped (on the next write).
    pub fn open_with(path: PathBuf, storage: Arc<Storage>) -> std::io::Result<Self> {
        remove_stale_temps(&path)?;
        let stored: BTreeMap<String, Tombstone> = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        let now = now_secs();
        let computers = stored
            .into_iter()
            .filter(|(_, t)| !t.expired(now))
            .map(|(id, t)| (key(id.split('/').next().unwrap_or(&id), &t.owner), t))
            .collect();
        Ok(Self {
            file: StateFile::new(Some(path), store::PENDING_DELETIONS, storage),
            computers: Mutex::new(computers),
        })
    }

    /// Queues the file's new content (compact JSON, streamed by the writer
    /// thread to a temp file that replaces it). Never blocks on the disk.
    fn persist(&self, map: &Tombstones) -> Durable {
        if !self.file.is_persisted() {
            return Durable::ready();
        }
        let mut snapshot: BTreeMap<String, Tombstone> = BTreeMap::new();
        for ((computer, owner), t) in map {
            let id = if snapshot.contains_key(computer) {
                format!("{computer}/{owner}")
            } else {
                computer.clone()
            };
            snapshot.insert(id, t.clone());
        }
        self.file.replace(move |out| {
            serde_json::to_writer(&mut *out, &snapshot).map_err(std::io::Error::other)
        })
    }

    /// Swaps `next` in (in memory) and queues its write; [`Self::settle`]
    /// waits for it with the lock released.
    fn commit(&self, current: &mut Tombstones, next: Tombstones) -> Pending<Key, Tombstone> {
        Pending::swap(current, next, |m| self.persist(m))
    }

    /// Waits until the change is on disk; on a failed write it is undone
    /// (unless replaced since) and the caller gets the error.
    async fn settle(&self, pending: Pending<Key, Tombstone>) -> Result<(), String> {
        pending
            .settle(&self.computers, &self.file, |m| self.persist(m))
            .await
            .map_err(|e| e.to_string())
    }

    /// Records that `computer` (owned by `owner`, whose token hash was
    /// `token_sha256`) must delete `spaces`. That owner's record already
    /// there gains them (and the newest token hash); nothing to delete
    /// records nothing.
    pub async fn record(
        &self,
        computer: &str,
        owner: &str,
        token_sha256: &str,
        requested_by: Option<String>,
        spaces: Vec<PendingSpace>,
    ) -> Result<(), String> {
        self.record_at(
            computer,
            owner,
            token_sha256,
            requested_by,
            spaces,
            now_secs(),
        )
        .await
    }

    /// [`Self::record`] at `now`.
    pub async fn record_at(
        &self,
        computer: &str,
        owner: &str,
        token_sha256: &str,
        requested_by: Option<String>,
        spaces: Vec<PendingSpace>,
        now: u64,
    ) -> Result<(), String> {
        if spaces.is_empty() {
            return Ok(());
        }
        let (pending, out) = {
            let mut computers = self.computers.lock().expect("pending deletions");
            let mut next = computers.clone();
            next.retain(|_, t| !t.expired(now));
            let entry = next
                .entry(key(computer, owner))
                .or_insert_with(|| Tombstone {
                    owner: owner.to_owned(),
                    token_sha256: String::new(),
                    requested_by: None,
                    requested_at: now,
                    spaces: Vec::new(),
                });
            entry.token_sha256 = token_sha256.to_owned();
            entry.requested_by = requested_by;
            entry.requested_at = now;
            for s in spaces {
                if !entry.spaces.iter().any(|e| e.id == s.id) {
                    entry.spaces.push(s);
                }
            }
            (self.commit(&mut computers, next), ())
        };
        self.settle(pending).await?;
        Ok(out)
    }

    /// `owner`'s record of `computer`, unless there is none or it expired.
    pub fn get(&self, computer: &str, owner: &str) -> Option<Tombstone> {
        self.get_at(computer, owner, now_secs())
    }

    /// [`Self::get`] at `now`.
    pub fn get_at(&self, computer: &str, owner: &str, now: u64) -> Option<Tombstone> {
        self.computers
            .lock()
            .expect("pending deletions")
            .get(&key(computer, owner))
            .filter(|t| !t.expired(now))
            .cloned()
    }

    /// Whether `space` is waiting to be deleted on some computer (its id
    /// may not be registered again meanwhile).
    pub fn is_pending_space(&self, space: &str) -> bool {
        let now = now_secs();
        self.computers
            .lock()
            .expect("pending deletions")
            .values()
            .any(|t| !t.expired(now) && t.spaces.iter().any(|s| s.id == space))
    }

    /// The computer (and its owner) whose record names `token_sha256`, if any
    /// (and not expired).
    fn computer_for_token(&self, token_sha256: &str) -> Option<Key> {
        use subtle::ConstantTimeEq as _;
        let now = now_secs();
        self.computers
            .lock()
            .expect("pending deletions")
            .iter()
            .find(|(_, t)| {
                !t.expired(now)
                    && !t.token_sha256.is_empty()
                    && bool::from(t.token_sha256.as_bytes().ct_eq(token_sha256.as_bytes()))
            })
            .map(|(k, _)| k.clone())
    }

    /// `computer` deleted `space`: it leaves `owner`'s record, and the last
    /// one clears it. Returns whether it was pending.
    pub async fn ack(&self, computer: &str, owner: &str, space: &str) -> Result<bool, String> {
        self.ack_at(computer, owner, space, now_secs()).await
    }

    /// [`Self::ack`] at a given time (tests).
    pub async fn ack_at(
        &self,
        computer: &str,
        owner: &str,
        space: &str,
        now: u64,
    ) -> Result<bool, String> {
        let key = key(computer, owner);
        let (pending, out) = {
            let mut computers = self.computers.lock().expect("pending deletions");
            let mut next = computers.clone();
            next.retain(|_, t| !t.expired(now));
            let Some(t) = next.get_mut(&key) else {
                return Ok(false);
            };
            let before = t.spaces.len();
            t.spaces.retain(|s| s.id != space);
            let was = t.spaces.len() != before;
            if t.spaces.is_empty() {
                next.remove(&key);
            }
            if !was && next.len() == computers.len() {
                return Ok(false);
            }
            (self.commit(&mut computers, next), was)
        };
        self.settle(pending).await?;
        Ok(out)
    }

    /// Account deletion: forgets every record of `account`'s computers.
    /// Returns how many there were. The file is rewritten every call, so a
    /// retry after a failed write finishes the job.
    pub async fn erase_account(&self, account: &str) -> Result<usize, String> {
        let (pending, out) = {
            let mut computers = self.computers.lock().expect("pending deletions");
            let mut next = computers.clone();
            let before = next.len();
            next.retain(|_, t| t.owner != account);
            let gone = before - next.len();
            (self.commit(&mut computers, next), gone)
        };
        self.settle(pending).await?;
        Ok(out)
    }
}

pub(crate) fn routes() -> Router<Relay> {
    Router::new()
        .route("/v1/machines/{id}/pending-deletions", get(list))
        .route("/v1/machines/{id}/pending-deletions/{space}/ack", post(ack))
}

/// Lets only computer `id`'s own machine token through: the one it had
/// when removed (kept in the record), or its current one. Returns the
/// account it acts for: whose record it may read and ack.
fn authorize(relay: &Relay, headers: &HeaderMap, id: &str) -> Result<String, Response> {
    let Some(token) = bearer(headers, header::AUTHORIZATION.as_str()) else {
        return Err(error(StatusCode::UNAUTHORIZED, "missing computer token"));
    };
    if !token.starts_with(MACHINE_TOKEN_PREFIX) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "only the computer itself reads its pending deletions",
        ));
    }
    let hashed = hash_token(token);
    let recorded = || relay.pending_deletions.computer_for_token(&hashed);
    if let Some((_, owner)) = recorded().filter(|(computer, _)| computer == id) {
        // The computer acts for its owner, like with a current token.
        relay
            .erasures
            .hold(&[&owner], Holds::Caller)
            .map_err(|Erased| error(StatusCode::UNAUTHORIZED, ERASED))?;
        // Looked up again: the owner may have been erased before the hold.
        if recorded().is_some_and(|now| now == key(id, &owner)) {
            return Ok(owner);
        }
    }
    let other = match relay.machine_for_token(token) {
        Some(r) if r.id == id => return Ok(r.owner.id),
        Some(_) => true,
        None => recorded().is_some_and(|(_, owner)| !relay.erasures.is_erasing(&owner)),
    };
    if other {
        return Err(error(
            StatusCode::FORBIDDEN,
            "computer token belongs to another computer id",
        ));
    }
    Err(error(StatusCode::UNAUTHORIZED, "invalid relay token"))
}

/// What `GET .../pending-deletions` answers.
#[derive(Debug, Serialize)]
struct View {
    computer: String,
    spaces: Vec<PendingSpace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

async fn list(State(relay): State<Relay>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let owner = match authorize(&relay, &headers, &id) {
        Ok(owner) => owner,
        Err(r) => return r,
    };
    let t = relay.pending_deletions.get(&id, &owner);
    Json(View {
        computer: id,
        requested_at: t.as_ref().map(|t| t.requested_at),
        expires_at: t.as_ref().map(|t| t.requested_at.saturating_add(TTL_SECS)),
        spaces: t.map(|t| t.spaces).unwrap_or_default(),
    })
    .into_response()
}

async fn ack(
    State(relay): State<Relay>,
    Path((id, space)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let owner = match authorize(&relay, &headers, &id) {
        Ok(owner) => owner,
        Err(r) => return r,
    };
    let space = space.strip_prefix("relay:").unwrap_or(&space);
    match relay.pending_deletions.ack(&id, &owner, space).await {
        Ok(was) => {
            if was {
                tracing::info!(computer = %id, space, "pending Space deletion acknowledged");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!(
                computer = %id,
                space,
                error = %e,
                "pending deletion ack storage error"
            );
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(id: &str) -> PendingSpace {
        PendingSpace {
            id: id.into(),
            name: format!("{id}-name"),
        }
    }

    #[tokio::test]
    async fn records_merge_ack_clears_and_expire() {
        let p = PendingDeletions::in_memory();
        p.record_at("c1", "ada", "h1", None, vec![], 100)
            .await
            .unwrap();
        assert!(
            p.get_at("c1", "ada", 100).is_none(),
            "nothing to delete records nothing"
        );

        p.record_at(
            "c1",
            "ada",
            "h1",
            Some("dev".into()),
            vec![space("s1")],
            100,
        )
        .await
        .unwrap();
        p.record_at("c1", "ada", "h2", None, vec![space("s1"), space("s2")], 200)
            .await
            .unwrap();
        let t = p.get_at("c1", "ada", 200).unwrap();
        assert_eq!(t.spaces, vec![space("s1"), space("s2")]);
        assert_eq!((t.token_sha256.as_str(), t.requested_at), ("h2", 200));

        // Expiry counts from the latest request.
        assert!(p.get_at("c1", "ada", 200 + TTL_SECS - 1).is_some());
        assert!(p.get_at("c1", "ada", 200 + TTL_SECS).is_none());

        assert!(p.ack_at("c1", "ada", "s1", 200).await.unwrap());
        assert!(
            !p.ack_at("c1", "ada", "s1", 200).await.unwrap(),
            "idempotent"
        );
        assert!(!p.ack_at("c1", "ada", "nope", 200).await.unwrap());
        assert!(!p.ack_at("c9", "ada", "s2", 200).await.unwrap());
        assert!(p.ack_at("c1", "ada", "s2", 200).await.unwrap());
        assert!(
            p.computers.lock().unwrap().is_empty(),
            "the last ack clears it"
        );
    }

    #[tokio::test]
    async fn a_removed_computers_token_is_refused_while_its_owner_is_erased() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let token = format!("{MACHINE_TOKEN_PREFIX}c1");
        relay
            .pending_deletions
            .record("c1", "ada", &hash_token(&token), None, vec![space("s1")])
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let ask = |id: &'static str| {
            let (relay, headers) = (&relay, &headers);
            async move {
                let asked = relay
                    .erasures
                    .run(async { authorize(relay, headers, id).map_err(|r| r.status()) })
                    .await;
                asked.unwrap()
            }
        };
        assert_eq!(ask("c1").await, Ok("ada".to_owned()));
        assert_eq!(ask("c2").await, Err(StatusCode::FORBIDDEN));

        let erasing = relay.begin_erase("ada");
        assert_eq!(ask("c1").await, Err(StatusCode::UNAUTHORIZED));
        assert_eq!(ask("c2").await, Err(StatusCode::UNAUTHORIZED));
        relay.pending_deletions.erase_account("ada").await.unwrap();
        drop(erasing);
        assert_eq!(ask("c1").await, Err(StatusCode::UNAUTHORIZED));

        // Let in before the erasure, it is ended by it.
        relay
            .pending_deletions
            .record("c1", "ada", &hash_token(&token), None, vec![space("s1")])
            .await
            .unwrap();
        let ended = relay
            .erasures
            .run(async {
                authorize(&relay, &headers, "c1").unwrap();
                let _erasing = relay.begin_erase("ada");
                std::future::pending::<()>().await;
            })
            .await;
        assert_eq!(ended, Err(Holds::Caller));
    }

    #[tokio::test]
    async fn persists_drops_expired_on_load_and_erases_by_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.pending-deletions.json");
        let p = PendingDeletions::open_with(path.clone(), Arc::default()).unwrap();
        let now = now_secs();
        p.record_at(
            "old",
            "ada",
            "h0",
            None,
            vec![space("s0")],
            now - TTL_SECS - 1,
        )
        .await
        .unwrap();
        p.record_at("c1", "ada", "h1", None, vec![space("s1")], now)
            .await
            .unwrap();
        p.record_at("c2", "bob", "h2", None, vec![space("s2")], now)
            .await
            .unwrap();
        drop(p);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "private file");
        }

        let p = PendingDeletions::open_with(path.clone(), Arc::default()).unwrap();
        assert!(p.get("old", "ada").is_none(), "expired on load");
        assert!(p.get("c1", "ada").is_some() && p.get("c2", "bob").is_some());
        assert!(p.is_pending_space("s1") && !p.is_pending_space("s0"));
        assert_eq!(p.computer_for_token("h2"), Some(key("c2", "bob")));

        assert_eq!(p.erase_account("ada").await.unwrap(), 1);
        assert_eq!(p.erase_account("ada").await.unwrap(), 0);
        drop(p);
        let p = PendingDeletions::open_with(path, Arc::default()).unwrap();
        assert!(p.get("c1", "ada").is_none() && p.get("c2", "bob").is_some());
    }

    #[tokio::test]
    async fn each_owner_of_a_computer_id_has_a_record_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.pending-deletions.json");
        let p = PendingDeletions::open_with(path.clone(), Arc::default()).unwrap();
        p.record("c1", "ada", "h1", None, vec![space("s1")])
            .await
            .unwrap();
        p.record("c1", "bob", "h2", None, vec![space("s2")])
            .await
            .unwrap();
        drop(p);

        let p = PendingDeletions::open_with(path.clone(), Arc::default()).unwrap();
        let ada = p.get("c1", "ada").unwrap();
        assert_eq!(
            (ada.token_sha256.as_str(), ada.spaces),
            ("h1", vec![space("s1")])
        );
        let bob = p.get("c1", "bob").unwrap();
        assert_eq!(
            (bob.token_sha256.as_str(), bob.spaces),
            ("h2", vec![space("s2")])
        );
        assert!(
            !p.ack("c1", "bob", "s1").await.unwrap(),
            "not in his record"
        );
        assert!(p.ack("c1", "ada", "s1").await.unwrap());
        assert_eq!(p.erase_account("ada").await.unwrap(), 0);
        drop(p);

        // What is left is stored under the plain id, as one owner's always is.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with(r#"{"c1":"#), "{raw}");
        let p = PendingDeletions::open_with(path, Arc::default()).unwrap();
        assert!(p.get("c1", "ada").is_none() && p.get("c1", "bob").is_some());
    }
}
