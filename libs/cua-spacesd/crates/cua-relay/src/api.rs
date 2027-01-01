// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Machine directory API (account mode):
//!
//! - `GET  /.well-known/jwks.json`: the assertion signing key.
//! - `GET  /v1/info`
//! - `POST /v1/machines` (account): register a machine, get its token.
//! - `GET  /v1/machines` (account): owned + shared machines. A connected chat
//!   gets its owner's Cua Live computers, in brief ([`crate::connector`]).
//! - `GET | PATCH | DELETE /v1/machines/{id}`: removing a computer detaches
//!   the Spaces it provided (records whose `host` it is): they are kept, not
//!   listed and refused (403, "its computer was removed from the account")
//!   until the computer registers again with the same id.
//!   `DELETE ...?spaces=delete` (owner, not a computer token) also removes
//!   them and cuts their connections; the computer deletes them the next
//!   time it dials the relay ([`crate::pending_deletions`]).
//! - `POST /v1/machines/{id}/stop-sharing` | `start-sharing` (owner or the
//!   machine itself): cut every client and refuse new ones, or resume.
//! - `POST /v1/machines/{id}/leave` (anyone it is shared with, never the
//!   owner): take yourself off it. A direct share is removed from the
//!   allowlist or viewers; a team machine is hidden from your listing.
//!
//! Default Space settings and their resolution live in [`crate::spaces`]:
//! `GET | PUT /v1/spaces/settings` and `GET /v1/spaces/default?here=`.
//!
//! Account callers other than registration need an enrolled client device
//! (see [`crate::devices`]). A machine token only serves its own machine:
//! it reads its own record, stops sharing, undoes a stop it made itself and
//! unregisters; it cannot rename, change the allowlist, list or reach other
//! machines, or register.

// Handlers short-circuit with ready-made responses.
#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::auth_log::{self, Reason, Route};
use crate::device_api::{flag_grace, gate, session_header, Gate};
use crate::devices::AuditEvent;
use crate::directory::{
    DirectoryError, MachinePatch, MachineRecord, Owner, Role, MACHINE_TOKEN_PREFIX,
};
use crate::oidc::Identity;
use crate::server::{account_token, bearer, Registrant, Relay};

/// A connected client in a machine's presence list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientView {
    /// User id.
    pub id: String,
    /// Email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Open streams.
    pub streams: u32,
    /// First seen (Unix seconds).
    pub since: u64,
}

/// A machine as the directory API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineView {
    /// Machine id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Owner.
    pub owner: Owner,
    /// `owner` or `shared` (the caller's role; `owner` for the machine itself).
    pub role: String,
    /// Connected to the relay now.
    pub online: bool,
    /// False after stop-sharing.
    pub sharing: bool,
    /// spacesd version while online.
    pub version: String,
    /// Connection time while online.
    pub connected_at: Option<u64>,
    /// Client URL: `<public_url>/m/<id>`.
    pub url: String,
    /// [`MachineRecord::share_label`]: names the machine in the origins of
    /// its share links (`<s|p><key>-<share label>.<host domain>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_label: Option<String>,
    /// Allowlist (owner view only).
    pub allow: Vec<String>,
    /// View-only accounts (owner view only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub viewers: Vec<String>,
    /// Account users connected now.
    pub clients: Vec<ClientView>,
    /// For a Space a host provides: the host's machine id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// [`MachineRecord::confirmed`]: false shows as "new" until an enrolled
    /// device confirms it (`POST /v1/machines/{id}/confirm`, owner view
    /// only -- a shared viewer/editor does not need to know).
    pub confirmed: bool,
    /// [`MachineRecord::meta`] (what the registering client says about the
    /// machine; no secrets).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    /// The team the caller reaches this machine through (`team-…`), when
    /// it is not the owner's own share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

#[derive(Deserialize)]
struct RegisterBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    allow: Option<Vec<String>>,
    /// A Space a host provides: that host's machine id. The caller must be
    /// able to use the host (its owner, or an editor) from an enrolled
    /// device.
    #[serde(default)]
    host: Option<String>,
    /// [`MachineRecord::meta`]; replaces the machine's when given.
    #[serde(default)]
    meta: Option<BTreeMap<String, String>>,
}

#[derive(Serialize)]
struct RegisterReply {
    machine: MachineView,
    machine_token: String,
    jwks: serde_json::Value,
}

pub(crate) fn routes() -> Router<Relay> {
    Router::new()
        .route("/.well-known/jwks.json", get(jwks))
        .route("/v1/info", get(info))
        .route("/v1/machines", get(list).post(register))
        .route(
            "/v1/machines/{id}",
            get(get_one).patch(patch_one).delete(delete_one),
        )
        .route("/v1/machines/{id}/stop-sharing", post(stop_sharing))
        .route("/v1/machines/{id}/start-sharing", post(start_sharing))
        .route("/v1/machines/{id}/confirm", post(confirm))
        .route("/v1/machines/{id}/leave", post(leave))
}

/// A standard JSON API error (`{"error": message}`).
///
/// `401 Unauthorized` also includes `"code": "unauthenticated"` so every
/// `/v1/*` JSON route matches `device_api` and `push_api`. Other statuses omit
/// `code` unless passed explicitly to [`coded_error`] (for example, `cua-host`
/// attaches `code` suffixes to `403` errors).
pub(crate) fn error(status: StatusCode, message: impl Into<String>) -> Response {
    if status == StatusCode::UNAUTHORIZED {
        return coded_error(status, "unauthenticated", message);
    }
    (status, Json(serde_json::json!({"error": message.into()}))).into_response()
}

/// [`error`] with a stable `code` next to the reason, for a refusal the
/// apps answer with a screen of their own (the reason stays for people and
/// older apps; the code is what an app matches on).
pub(crate) fn coded_error(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(serde_json::json!({"error": message.into(), "code": code})),
    )
        .into_response()
}

/// The `code` of the refusal of a new computer that arrived with neither an
/// enrolled device's signature, a sign-in that proved a second factor, nor
/// a pairing code (S5): the apps ask the person to confirm it is them.
pub const NEW_COMPUTER_NEEDS_PROOF: &str = "new_computer_needs_proof";

fn directory_error(e: DirectoryError) -> Response {
    let status = match &e {
        DirectoryError::Invalid(_) => StatusCode::BAD_REQUEST,
        DirectoryError::Forbidden(_) => StatusCode::FORBIDDEN,
        DirectoryError::NotFound => StatusCode::NOT_FOUND,
        DirectoryError::Conflict(_) => StatusCode::CONFLICT,
        DirectoryError::Storage(_) => {
            tracing::error!(error = %e, "directory storage error");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
        }
    };
    error(status, e.to_string())
}

/// A connected machine that heartbeated within this many seconds is live
/// (machines heartbeat every 15 s): re-registering it needs its machine token
/// or an enrolled device. Past it, the owner's account token is enough.
pub const LIVE_HEARTBEAT_SECS: u64 = 45;

/// `tracing` target of the re-register decision lines.
pub const REGISTER_LOG_TARGET: &str = "cua_relay::register";

/// Header a host re-running setup sends its current machine token in, so
/// rotating an existing machine's token needs the machine (or an enrolled
/// device), not just an account session.
pub const MACHINE_AUTHORIZATION_HEADER: &str = "x-cua-machine-authorization";

pub(crate) enum Caller {
    /// An account user and how their device stands.
    Account(Identity, Result<Gate, String>),
    Machine(MachineRecord),
}

impl Caller {
    /// Fails for an account caller whose device is not enrolled (after the
    /// grace period).
    pub(crate) fn require_device(&self) -> Result<(), Response> {
        match self {
            Caller::Account(_, Err(m)) => Err(error(StatusCode::FORBIDDEN, m.clone())),
            _ => Ok(()),
        }
    }

    /// A phone must have signed in just now to do this (see
    /// [`crate::device_api::phone_needs_recent_sign_in`]).
    pub(crate) fn phone_needs_recent_sign_in(&self, relay: &Relay) -> Result<(), Response> {
        match self {
            Caller::Account(who, Ok(g)) => {
                crate::device_api::phone_needs_recent_sign_in(relay, who, g.device())
            }
            _ => Ok(()),
        }
    }

    /// The acting device (enrolled account device) or `machine`.
    pub(crate) fn actor(&self) -> Option<String> {
        match self {
            Caller::Account(_, Ok(g)) => g.device().map(str::to_owned),
            Caller::Account(_, Err(_)) => None,
            Caller::Machine(_) => Some("machine".into()),
        }
    }

    fn in_grace(&self) -> bool {
        matches!(self, Caller::Account(_, Ok(Gate::Grace)))
    }
}

fn finish(relay: &Relay, caller: &Caller, mut response: Response) -> Response {
    if caller.in_grace() {
        flag_grace(relay, response.headers_mut());
    }
    response
}

pub(crate) async fn caller(relay: &Relay, headers: &HeaderMap) -> Result<Caller, Response> {
    let machine_token = bearer(headers, header::AUTHORIZATION.as_str())
        .filter(|t| t.starts_with(MACHINE_TOKEN_PREFIX));
    if let Some(token) = machine_token {
        let record = relay.machine_for_token(token).ok_or_else(|| {
            auth_log::rejected(headers, Route::Machines, Reason::UnknownMachineToken, None);
            error(StatusCode::UNAUTHORIZED, "invalid computer token")
        })?;
        if relay.directory.is_detached(&record) {
            return Err(error(StatusCode::FORBIDDEN, DETACHED_MESSAGE));
        }
        return Ok(Caller::Machine(record));
    }
    let Some(oidc) = &relay.config.oidc else {
        return Err(error(
            StatusCode::NOT_FOUND,
            "account mode is not enabled on this relay",
        ));
    };
    let Some(token) = account_token(headers) else {
        auth_log::rejected(headers, Route::Machines, Reason::MissingToken, None);
        return Err(error(StatusCode::UNAUTHORIZED, "missing account token"));
    };
    relay
        .account_for_token(oidc, token)
        .await
        .map(|who| {
            let g = gate(relay, session_header(headers), &who);
            Caller::Account(who, g)
        })
        .map_err(|e| {
            auth_log::rejected(headers, Route::Machines, e.reason, Some(&e.facts));
            error(StatusCode::UNAUTHORIZED, e.client_message())
        })
}

impl FromRequestParts<Relay> for Caller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        caller(state, &parts.headers).await
    }
}

struct AccountCaller(Identity, Result<Gate, String>);

impl FromRequestParts<Relay> for AccountCaller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        let (who, gate) = account_caller(state, &parts.headers).await?;
        Ok(Self(who, gate))
    }
}

/// Returns `true` when the device that minted `p` is missing or revoked.
fn pairing_creator_revoked(relay: &Relay, p: &crate::pairing::PairingRecord) -> bool {
    p.created_by.as_deref().is_some_and(|d| {
        relay.devices.get(d).is_none_or(|r| {
            r.state(crate::assertion::now_secs()) == crate::devices::DeviceState::Revoked
        })
    })
}

struct RegisterCaller {
    who: Identity,
    device: Result<Gate, String>,
    pairing: Option<crate::pairing::PairingRecord>,
}

impl FromRequestParts<Relay> for RegisterCaller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        // A machine added by link or QR presents the pairing code an enrolled
        // device minted, instead of an account token: it registers as that
        // account (see `crate::pairing`). The code is spent only once the
        // registration goes through.
        if let Some(code) = bearer(&parts.headers, header::AUTHORIZATION.as_str())
            .filter(|t| t.starts_with(crate::pairing::PAIRING_TOKEN_PREFIX))
        {
            let pairing = state
                .pairing
                .peek(code)
                .and_then(|p| {
                    // Revoking a device also voids the codes it made.
                    // So does erasing the account.
                    if pairing_creator_revoked(state, &p) || state.admit(&p.identity()).is_err() {
                        Err(crate::pairing::PairingError::Invalid)
                    } else {
                        Ok(p)
                    }
                })
                .map_err(|e| {
                    auth_log::rejected(
                        &parts.headers,
                        Route::Machines,
                        Reason::InvalidPairingCode,
                        None,
                    );
                    error(StatusCode::UNAUTHORIZED, e.to_string())
                })?;
            return Ok(Self {
                who: pairing.identity(),
                device: Err("registered with a pairing code".to_string()),
                pairing: Some(pairing),
            });
        }
        match caller(state, &parts.headers).await? {
            Caller::Account(who, device) => Ok(Self {
                who,
                device,
                pairing: None,
            }),
            Caller::Machine(_) => Err(error(
                StatusCode::FORBIDDEN,
                "register with an account token",
            )),
        }
    }
}

/// An account caller (never a machine token) and how its device stands.
pub(crate) async fn account_caller(
    relay: &Relay,
    headers: &HeaderMap,
) -> Result<(Identity, Result<Gate, String>), Response> {
    match caller(relay, headers).await? {
        Caller::Account(who, gate) => Ok((who, gate)),
        Caller::Machine(_) => Err(error(
            StatusCode::FORBIDDEN,
            "a machine token cannot do this",
        )),
    }
}

/// The connection of `record`'s computer, while it is online.
pub(crate) fn live(
    relay: &Relay,
    record: &MachineRecord,
) -> Option<std::sync::Arc<crate::server::Machine>> {
    relay.machine(&record.id).filter(
        |m| matches!(&m.registrant, Registrant::Account(owner) if owner == &record.owner.id),
    )
}

fn view(relay: &Relay, headers: &HeaderMap, record: &MachineRecord, role: Role) -> MachineView {
    let live = live(relay, record);
    let clients = live
        .as_ref()
        .map(|m| {
            m.presence()
                .into_iter()
                .map(|(id, c)| ClientView {
                    id,
                    email: c.email,
                    name: c.name,
                    streams: c.streams,
                    since: c.since,
                })
                .collect()
        })
        .unwrap_or_default();
    MachineView {
        id: record.id.clone(),
        name: record.name.clone(),
        owner: record.owner.clone(),
        role: role.as_str().into(),
        online: live.is_some(),
        sharing: record.sharing,
        version: live.as_ref().map(|m| m.version.clone()).unwrap_or_default(),
        connected_at: live.as_ref().map(|m| {
            m.connected_at
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        }),
        url: relay.machine_url(headers, &record.id),
        share_label: Some(record.share_label.clone()).filter(|l| !l.is_empty()),
        allow: if role == Role::Owner {
            record.allow.clone()
        } else {
            Vec::new()
        },
        viewers: if role == Role::Owner {
            record.viewers.clone()
        } else {
            Vec::new()
        },
        clients: if role == Role::Owner {
            clients
        } else {
            Vec::new()
        },
        host: record.host.clone(),
        confirmed: record.confirmed,
        meta: record.meta.clone(),
        team: None,
    }
}

/// The record `id` and the caller's role; the machine itself acts as owner.
fn authorize(caller: &Caller, relay: &Relay, id: &str) -> Result<(MachineRecord, Role), Response> {
    match caller {
        Caller::Machine(record) if record.id == id => Ok((record.clone(), Role::Owner)),
        Caller::Machine(_) => Err(error(
            StatusCode::FORBIDDEN,
            "computer token for another computer",
        )),
        Caller::Account(who, _) => {
            let record = relay
                .machine_record(id)
                .ok_or_else(|| directory_error(DirectoryError::NotFound))?;
            // Machines not shared with the caller are indistinguishable from
            // missing ones.
            let (role, _) = relay
                .machine_role(&record, who)
                .ok_or_else(|| directory_error(DirectoryError::NotFound))?;
            Ok((record, role))
        }
    }
}

fn require_owner(role: Role) -> Result<(), Response> {
    (role == Role::Owner)
        .then_some(())
        .ok_or_else(|| error(StatusCode::FORBIDDEN, "only the owner can do this"))
}

async fn jwks(State(relay): State<Relay>) -> Response {
    Json(relay.key.jwks()).into_response()
}

async fn info(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    Json(serde_json::json!({
        "public_url": relay.public_url(&headers),
        "issuer": relay.config.oidc.as_ref().map(|o| o.config().issuer.clone()),
        "account_auth": relay.config.oidc.is_some(),
        "static_tokens": !relay.config.tokens.is_empty(),
        // Present when this relay coordinates the WireGuard®-based mesh;
        // clients and machines compare `version` before using it.
        "mesh": crate::mesh::info(&relay),
        // False once a write of the relay's state files fails, until one
        // succeeds again (a full or read-only state volume).
        // (Details: GET /readyz.)
        "state_writable": relay.storage.writes_ok(),
    }))
    .into_response()
}

async fn register(
    State(relay): State<Relay>,
    RegisterCaller {
        who,
        device,
        pairing,
    }: RegisterCaller,
    headers: HeaderMap,
    body: Json<RegisterBody>,
) -> Response {
    if pairing.is_some() && body.host.is_some() {
        return error(
            StatusCode::FORBIDDEN,
            "a pairing code adds a machine, not a Space on a host",
        );
    }
    // An id currently connected with a static relay token belongs to that
    // (self-hosted) machine: an account cannot take it over. Checked here to
    // refuse early; `Relay::register_machine` settles it.
    if relay.static_connected(&body.id) {
        return error(
            StatusCode::CONFLICT,
            "computer id is connected with a relay token",
        );
    }
    // Deleted means deleted: a Space its owner deleted with its computer is
    // not registered again before that computer has deleted it.
    if relay.pending_deletions.is_pending_space(&body.id) {
        return error(
            StatusCode::GONE,
            "this Space was deleted; its computer deletes it the next time it comes online",
        );
    }
    let existing = relay.directory.get(&body.id);
    let existed = existing.is_some();
    // Registering a new machine needs only the account (hosting never
    // enrolls the host as a client). Re-registering an existing one rotates
    // its token, which cuts the running host off, so while that host is
    // live it also needs the current machine token (the host re-running
    // setup) or an enrolled device: a stray account session cannot knock a
    // live host offline or take it over. A record whose host is gone (a
    // setup that registered and then died, a reinstall that lost the
    // machine token) has nothing to protect, and its owner's account token
    // re-registers it, the way it registered it in the first place.
    if let Some(record) = &existing {
        if record.owner.id == who.account {
            let by_machine = bearer(&headers, MACHINE_AUTHORIZATION_HEADER)
                .and_then(|t| relay.machine_for_token(t))
                .is_some_and(|m| m.id == record.id);
            let live = relay.machine(&record.id).filter(|m| {
                matches!(&m.registrant, Registrant::Account(owner) if owner == &record.owner.id)
            });
            let heartbeat_age = live.as_ref().map(|m| m.heartbeat_age().as_secs());
            let on_mesh = relay.mesh.account_connected(&record.id, &record.owner.id);
            let online = on_mesh || heartbeat_age.is_some_and(|age| age <= LIVE_HEARTBEAT_SECS);
            let path = if by_machine {
                "machine_token"
            } else if device.is_ok() {
                "enrolled_device"
            } else if !online {
                "stale_record"
            } else {
                "refused_live_machine"
            };
            tracing::info!(
                target: REGISTER_LOG_TARGET,
                path,
                connected = live.is_some() || on_mesh,
                heartbeat_age_secs = heartbeat_age,
                "machine re-register"
            );
            if path == "refused_live_machine" {
                let m = device.as_ref().err().cloned().unwrap_or_default();
                return error(
                    StatusCode::FORBIDDEN,
                    format!("re-registering this computer needs its computer token or an enrolled device ({m})"),
                );
            }
        }
    }
    // A Space on someone's host: only an account that can use that host
    // (its owner or an editor, never a viewer), from an enrolled device.
    if let Some(host) = body.host.as_deref() {
        if let Err(m) = &device {
            return error(
                StatusCode::FORBIDDEN,
                format!("adding a Space to a host needs an enrolled device ({m})"),
            );
        }
        match relay.directory.get(host).and_then(|h| h.role_of(&who)) {
            Some(Role::Owner | Role::Shared) => {}
            Some(Role::Viewer) => {
                return error(
                    StatusCode::FORBIDDEN,
                    "that host is shared with you to watch only",
                )
            }
            None => return error(StatusCode::NOT_FOUND, "no such host computer"),
        }
    }
    let actor = match &pairing {
        Some(p) => p.created_by.clone(),
        None => device
            .as_ref()
            .ok()
            .and_then(|g| g.device().map(str::to_owned)),
    };
    let is_new = existing.is_none();
    // A brand-new machine still needs only the account token (hosting never
    // enrolls the host as a client), but one that arrives with neither an
    // enrolled device's signature (the device session already verified
    // above) nor a sign-in whose token proves MFA is not proven the way a
    // registration this relay can vouch for is: it starts unconfirmed, so a
    // rogue machine a stolen session registered stands out in the apps
    // instead of blending in (S5). Device enrollment being off on this
    // relay (`Gate::Off`) has no such signal to withhold, so it does not
    // flag anything.
    let proven = matches!(
        device,
        Ok(crate::device_api::Gate::Device(_)) | Ok(crate::device_api::Gate::Off)
    ) || who.mfa
        || pairing.as_ref().is_some_and(|p| p.proven);
    // With phone support on, a new computer is added from an enrolled device
    // or with a pairing code, never by a token alone (a stolen token could
    // otherwise plant a computer that looks like the owner's), and a phone
    // adds none.
    if relay.config.push.is_some() {
        if let Ok(crate::device_api::Gate::Device(d)) = &device {
            if relay.devices.is_phone(d) {
                return error(StatusCode::FORBIDDEN, "a phone does not host computers");
            }
        }
        if is_new && !proven {
            return coded_error(
                StatusCode::FORBIDDEN,
                NEW_COMPUTER_NEEDS_PROOF,
                "add computers from a computer you already added, or with a pairing code",
            );
        }
    }
    let meta = body.meta.clone();
    // Metadata is checked before anything is registered.
    if let Some(meta) = meta.clone() {
        if let Err(e) = crate::directory::clean_meta(meta) {
            return directory_error(e);
        }
    }
    if !crate::valid_machine_id(&body.id) {
        return directory_error(DirectoryError::Invalid("invalid machine id".into()));
    }
    // Team-only sharing (hosted relay): the people a registration shares with
    // are checked like the ones a `PATCH` adds.
    #[cfg(feature = "hosted")]
    if let Err(r) = crate::team_sharing::check_added_shares(
        &relay,
        &body.id,
        &who.account,
        existing.as_ref().filter(|r| r.owner.id == who.account),
        &crate::directory::MachinePatch {
            allow: body.allow.clone(),
            ..Default::default()
        },
    )
    .await
    {
        return r;
    }
    let old_allow = existing.map(|r| r.allow).unwrap_or_default();
    // Single use: of two registrations racing on one code only one spends it.
    if let Some(p) = &pairing {
        // Re-check after body extraction: the minting device may have been
        // revoked while the caller was sending the request body.
        if pairing_creator_revoked(&relay, p) {
            auth_log::rejected(&headers, Route::Machines, Reason::InvalidPairingCode, None);
            return error(
                StatusCode::UNAUTHORIZED,
                crate::pairing::PairingError::Invalid.to_string(),
            );
        }
        if let Err(e) = relay.pairing.spend(&p.id, &body.id).await {
            return match e {
                crate::pairing::PairingError::Storage(_) => {
                    tracing::error!(error = %e, "pairing spend storage error");
                    error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                }
                other => error(StatusCode::UNAUTHORIZED, other.to_string()),
            };
        }
    }
    let name = pairing
        .as_ref()
        .and_then(|p| p.name.clone())
        .or_else(|| body.name.clone());
    let registered = relay
        .register_machine(
            &who,
            &body.id,
            name.as_deref(),
            body.allow.as_deref(),
            proven,
        )
        .await;
    if let (Err(_), Some(p)) = (&registered, &pairing) {
        relay.pairing.unspend(&p.id);
    }
    match registered {
        Ok((record, token)) => {
            let record = match body.host.as_deref() {
                Some(host) => match relay.directory.set_host(&record.id, Some(host)).await {
                    Ok(r) => r,
                    Err(e) => return directory_error(e),
                },
                None => record,
            };
            let record = match meta {
                Some(meta) => match relay.directory.set_meta(&record.id, meta).await {
                    Ok(r) => r,
                    Err(e) => return directory_error(e),
                },
                None => record,
            };
            tracing::info!(machine = %record.id, account = %crate::ident::tag(&who.account), confirmed = %record.confirmed, "machine registered");
            relay.devices.audit(
                &who.account,
                AuditEvent::new(if existed {
                    "machine_reregistered"
                } else {
                    "machine_registered"
                })
                .device(actor.as_deref())
                .machine(&record.id)
                .detail(match (&record.host, &pairing) {
                    (Some(host), _) => format!("{} (a Space on host {host})", record.name),
                    (None, Some(p)) => {
                        format!("{} (added with pairing code {})", record.name, p.id)
                    }
                    (None, None) => record.name.clone(),
                }),
            );
            if !existed && !record.confirmed {
                relay.devices.audit(
                    &who.account,
                    AuditEvent::new("machine_unconfirmed")
                        .device(actor.as_deref())
                        .machine(&record.id)
                        .detail("registered with an account token only; confirm it from an enrolled device if you recognize it"),
                );
            }
            audit_allow_changes(&relay, &record, &old_allow, actor.as_deref());
            // A team code adds the machine to that team, as its minting
            // owner or admin would (`POST /v1/teams/{id}/machines`). If that
            // is refused now (the minter is no longer a manager, a macOS
            // Space), the machine stays the account's own.
            if let Some((p, team)) = pairing
                .as_ref()
                .and_then(|p| p.team.as_deref().map(|t| (p, t)))
            {
                let added = relay
                    .teams
                    .add_machine(
                        team,
                        &crate::teams::Actor {
                            who: &who,
                            device: p.created_by.as_deref(),
                        },
                        &record,
                        None,
                        None,
                    )
                    .await;
                if let Err(e) = added {
                    tracing::info!(machine = %record.id, error = %e, "pairing code: not added to its team");
                    relay.devices.audit(
                        &who.account,
                        AuditEvent::new("pairing_team_refused")
                            .device(actor.as_deref())
                            .machine(&record.id)
                            .detail(format!("{team}: {e}")),
                    );
                }
            }
            let reply = RegisterReply {
                machine: view(&relay, &headers, &record, Role::Owner),
                machine_token: token,
                jwks: relay.key.jwks(),
            };
            let status = if existed {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (status, Json(reply)).into_response()
        }
        Err(e) => directory_error(e),
    }
}

async fn list(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    if crate::connector::presents_connector(&headers) {
        return match crate::connector::caller(&relay, &headers, Route::Machines).await {
            Ok((who, _)) => {
                let machines = crate::connector::machines(&relay, &who);
                Json(serde_json::json!({ "machines": machines })).into_response()
            }
            Err((status, message)) => error(status, message),
        };
    }
    let caller = match caller(&relay, &headers).await {
        Ok(caller) => caller,
        Err(refused) => return refused,
    };
    // A signed-in device that is not enrolled (never, waiting for
    // approval, expired) and so sends no device session still sees which
    // machines the account has, so the apps can list them with a
    // greyed-out Connect and say how to enroll. It gets names only: no
    // address, allowlist, viewers, version or who is connected, and every
    // route that reaches a machine still needs an enrolled device. A
    // session that was sent and is not valid (another account's, revoked,
    // or forgotten by a relay restart) is refused as before, so a client
    // opens a new one.
    let locked =
        matches!(&caller, Caller::Account(_, Err(_))) && session_header(&headers).is_none();
    if !locked {
        if let Err(r) = caller.require_device() {
            return r;
        }
    }
    let machines = match &caller {
        Caller::Account(who, gate) => {
            // An enrolled device of an invited email joins the teams that
            // invited it (any client, also one that predates teams).
            let source = relay.org.source();
            if let (false, Ok(g), false) =
                (locked, gate, source == crate::org_access::TeamsSource::Org)
            {
                let device = g.device();
                let name = device
                    .and_then(|d| relay.devices.get(d))
                    .map(|d| d.name)
                    .unwrap_or_default();
                relay
                    .teams
                    .accept_email_invites(&crate::teams::Actor { who, device }, &name)
                    .await;
            }
            let mut visible = visible_machines(&relay, who, source).await;
            // A Space whose computer was removed from the account stays
            // stored but is not listed (see [`Directory::is_detached`]).
            visible.retain(|(r, ..)| !relay.directory.is_detached(r));
            visible
                .into_iter()
                .map(|(r, role, team)| {
                    let mut v = if locked {
                        locked_view(&relay, &r, role)
                    } else {
                        view(&relay, &headers, &r, role)
                    };
                    v.team = team;
                    v
                })
                .collect::<Vec<_>>()
        }
        Caller::Machine(record) => vec![view(&relay, &headers, record, Role::Owner)],
    };
    let mut response = Json(serde_json::json!({ "machines": machines })).into_response();
    if locked {
        response.headers_mut().insert(
            crate::devices::ENROLLMENT_HEADER,
            axum::http::HeaderValue::from_static(NOT_ENROLLED_FLAG),
        );
    }
    finish(&relay, &caller, response)
}

/// Every machine `who` can see, with the role and the team (or org) it
/// reaches it through: their own and directly shared ones, then their
/// teams' (or organizations'), minus team machines they left. Detached
/// Spaces are included; callers that list drop them.
pub(crate) async fn visible_machines(
    relay: &Relay,
    who: &Identity,
    source: crate::org_access::TeamsSource,
) -> Vec<(MachineRecord, Role, Option<String>)> {
    // The account's own and shared machines, then its teams'.
    let mut visible: Vec<(MachineRecord, Role, Option<String>)> = relay
        .directory
        .visible_to(who)
        .into_iter()
        .map(|(r, role)| (r, role, None))
        .collect();
    // Organizations (shadow / org): each org's machine list from
    // the Spaces API. Listing is not access: opening one still asks
    // the API (member, device approval).
    let mut org_listed: Vec<(MachineRecord, String)> = Vec::new();
    if source.evaluates_orgs() {
        for org in &who.orgs {
            let Ok(ids) = relay.org.org_machines(org.key()).await else {
                continue;
            };
            for machine in ids {
                if visible.iter().any(|(r, ..)| r.id == machine)
                    || org_listed.iter().any(|(r, _)| r.id == machine)
                {
                    continue;
                }
                let Some(r) = relay.directory.get(&machine) else {
                    continue;
                };
                // Listed only while the record's owner is a member
                // of the same org (a binding takes any id).
                let owner_in_org = relay
                    .org
                    .access(&r.owner.id, org.key(), &machine, None)
                    .await
                    .is_ok_and(|a| a.member);
                if owner_in_org {
                    org_listed.push((r, org.key().to_owned()));
                }
            }
        }
    }
    if source == crate::org_access::TeamsSource::Org {
        for (r, org) in org_listed {
            visible.push((r, Role::Shared, Some(org)));
        }
    } else {
        let own = visible.len();
        for (machine, team) in relay.teams.machines_for(&who.account) {
            if visible.iter().any(|(r, ..)| r.id == machine) {
                continue;
            }
            // Only while the team's grant on it still holds.
            if let Some(r) = relay.directory.get(&machine) {
                if relay
                    .machine_role(&r, who)
                    .is_some_and(|(_, t)| t.contains(&team))
                {
                    visible.push((r, Role::Shared, Some(team)));
                }
            }
        }
        if source == crate::org_access::TeamsSource::Shadow {
            let file: std::collections::BTreeSet<&str> =
                visible[own..].iter().map(|(r, ..)| r.id.as_str()).collect();
            let org: std::collections::BTreeSet<&str> =
                org_listed.iter().map(|(r, _)| r.id.as_str()).collect();
            for m in file.symmetric_difference(&org) {
                let decision = if org.contains(m) {
                    crate::org_access::OrgDecision::Granted { org: String::new() }
                } else {
                    crate::org_access::OrgDecision::NotShared
                };
                relay
                    .org
                    .shadow("list", &who.user, m, file.contains(m), &decision);
            }
        }
    }
    // A team machine the caller left stays out of their listing.
    visible.retain(|(r, _, team)| team.is_none() || !r.hidden_from(&who.account));
    visible
}

/// `x-cua-device-enrollment` on a listing for a device that is not
/// enrolled: the machines are listed by name only and cannot be reached.
pub const NOT_ENROLLED_FLAG: &str = "not-enrolled";

/// [`view`] for a device that is not enrolled: what the machine is called,
/// whether it is online and what it is (a host, a Space a host provides,
/// a Space in your cloud), nothing that reaches or describes access to it.
fn locked_view(relay: &Relay, record: &MachineRecord, role: Role) -> MachineView {
    let online = relay.machine(&record.id).is_some_and(
        |m| matches!(&m.registrant, Registrant::Account(owner) if owner == &record.owner.id),
    );
    MachineView {
        id: record.id.clone(),
        name: record.name.clone(),
        owner: record.owner.clone(),
        role: role.as_str().into(),
        online,
        sharing: record.sharing,
        version: String::new(),
        connected_at: None,
        url: String::new(),
        share_label: None,
        allow: Vec::new(),
        viewers: Vec::new(),
        clients: Vec::new(),
        // With phone support on, a token with no enrolled device learns names, not
        // which Space belongs to which computer or what a computer reports.
        host: if relay.config.push.is_some() {
            None
        } else {
            record.host.clone()
        },
        confirmed: record.confirmed,
        meta: if relay.config.push.is_some() {
            Default::default()
        } else {
            record.meta.clone()
        },
        team: None,
    }
}

async fn get_one(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = caller.require_device() {
        return r;
    }
    match authorize(&caller, &relay, &id) {
        Ok((record, role)) => {
            let mut v = view(&relay, &headers, &record, role);
            if let Caller::Account(who, _) = &caller {
                v.team = relay
                    .machine_role(&record, who)
                    .and_then(|(_, t)| t.into_iter().next());
            }
            finish(&relay, &caller, Json(v).into_response())
        }
        Err(r) => r,
    }
}

fn apply_sharing(relay: &Relay, record: &MachineRecord) {
    if !record.sharing {
        if let Some(machine) = relay.machine(&record.id) {
            machine.cut_clients();
        }
        tracing::info!(machine = %record.id, "sharing stopped; clients cut");
    }
}

async fn patch_one(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(patch): Json<MachinePatch>,
) -> Response {
    if let Caller::Machine(_) = caller {
        return error(
            StatusCode::FORBIDDEN,
            "a computer token cannot rename the computer or change who it is shared with; use your account",
        );
    }
    if let Err(r) = caller.require_device() {
        return r;
    }
    if let Err(r) = caller.phone_needs_recent_sign_in(&relay) {
        return r;
    }
    let (before, role) = match authorize(&caller, &relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_owner(role) {
        return r;
    }
    // Team-only sharing (hosted relay).
    #[cfg(feature = "hosted")]
    if let Err(r) = crate::team_sharing::check_added_shares(
        &relay,
        &id,
        &before.owner.id,
        Some(&before),
        &patch,
    )
    .await
    {
        return r;
    }
    let actor = caller.actor();
    match relay.directory.update(&id, &patch).await {
        Ok(record) => {
            apply_sharing(&relay, &record);
            audit_allow_changes(&relay, &record, &before.allow, actor.as_deref());
            audit_viewer_changes(&relay, &record, &before.viewers, actor.as_deref());
            #[cfg(feature = "hosted")]
            crate::hosted::notify_email_invites(&relay, &before, &record);
            if before.sharing != record.sharing {
                audit_sharing(&relay, &record, actor.as_deref());
            }
            if patch.allow.is_some() || patch.viewers.is_some() {
                // Revoked accounts lose their open streams and outstanding
                // tickets, and so does an account whose role dropped (an
                // editor turned viewer must not keep an input stream it
                // opened as an editor). No one else is cut (CUA-1417).
                relay.reauthorize(Some(std::slice::from_ref(&id)));
            }
            Json(view(&relay, &headers, &record, Role::Owner)).into_response()
        }
        Err(e) => directory_error(e),
    }
}

/// The message for a Space whose computer was removed from the account.
pub const DETACHED_MESSAGE: &str = "its computer was removed from the account";

/// `DELETE /v1/machines/{id}`: removes the computer. Spaces it provided
/// (records whose `host` is this id) are kept but detached: not listed, not
/// reachable, back unchanged when the computer registers again with the
/// same id. `?spaces=delete` also removes those records (the computer's
/// owner only) and cuts their connections, and records them as pending
/// deletions ([`crate::pending_deletions`]) first: the computer deletes
/// them, files included, the next time it dials the relay.
async fn delete_one(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let delete_spaces = match query.get("spaces").map(String::as_str) {
        None => false,
        Some("delete") => true,
        Some(_) => return error(StatusCode::BAD_REQUEST, "spaces: delete"),
    };
    if let Err(r) = caller.require_device() {
        return r;
    }
    if let Err(r) = caller.phone_needs_recent_sign_in(&relay) {
        return r;
    }
    let (record, role) = match authorize(&caller, &relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_owner(role) {
        return r;
    }
    if delete_spaces && matches!(caller, Caller::Machine(_)) {
        return error(
            StatusCode::FORBIDDEN,
            "a computer token cannot delete its Spaces; use your account",
        );
    }
    // The intent is durable before any record goes: a failed write refuses
    // the removal, so no Space is forgotten without its delete pending.
    if delete_spaces {
        let spaces = relay
            .directory
            .children_of(&id)
            .into_iter()
            .map(|c| crate::pending_deletions::PendingSpace {
                id: c.id,
                name: c.name,
            })
            .collect();
        if let Err(e) = relay
            .pending_deletions
            .record(
                &id,
                &record.owner.id,
                &record.token_sha256,
                caller.actor().or_else(|| Some(record.owner.id.clone())),
                spaces,
            )
            .await
        {
            tracing::error!(machine = %id, error = %e, "pending deletions not recorded");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not record the Spaces to delete; nothing was removed",
            );
        }
    }
    match relay.directory.remove(&id).await {
        Ok(removed) => {
            relay.drop_machine(&id);
            relay.teams.forget_machine(&id);
            // Its Spaces lose their computer: cut them either way, then
            // forget them only when asked to.
            for child in relay.directory.children_of(&id) {
                relay.drop_machine(&child.id);
                if !delete_spaces {
                    continue;
                }
                if let Err(e) = remove_space(&relay, &child, &id, caller.actor()).await {
                    return directory_error(e);
                }
            }
            tracing::info!(machine = %id, "machine removed");
            relay.devices.audit(
                &removed.owner.id,
                AuditEvent::new("machine_removed")
                    .device(caller.actor().as_deref())
                    .machine(&id),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => directory_error(e),
    }
}

/// Removes `space`, which the removed computer `computer` provided, and writes
/// so to its owner's audit log. The owner may be somebody else: their erasure
/// waits for this write but does not end the caller's request, and a Space
/// their erasure removes, or has removed, is left to it.
async fn remove_space(
    relay: &Relay,
    space: &MachineRecord,
    computer: &str,
    actor: Option<String>,
) -> Result<(), DirectoryError> {
    let owner = &space.owner.id;
    let Some(_hold) = relay.erasures.try_hold_sync(&[owner]) else {
        return Ok(());
    };
    // `space` was read before the hold: it may be gone, or somebody else's.
    if relay
        .directory
        .get(&space.id)
        .is_none_or(|now| now.owner.id != *owner)
    {
        return Ok(());
    }
    match relay.directory.remove(&space.id).await {
        Ok(_) => {
            relay.teams.forget_machine(&space.id);
            relay.devices.audit(
                owner,
                AuditEvent::new("machine_removed")
                    .device(actor.as_deref())
                    .machine(&space.id)
                    .detail(format!("Space of removed computer {computer}")),
            );
            Ok(())
        }
        // Whoever removed it wrote so.
        Err(DirectoryError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

async fn set_sharing(
    relay: Relay,
    caller: Caller,
    id: String,
    headers: HeaderMap,
    sharing: bool,
) -> Response {
    if let Err(r) = caller.require_device() {
        return r;
    }
    if let Err(r) = caller.phone_needs_recent_sign_in(&relay) {
        return r;
    }
    let (before, role) = match authorize(&caller, &relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_owner(role) {
        return r;
    }
    let by = match caller {
        Caller::Machine(_) => "machine",
        Caller::Account(..) => "owner",
    };
    // The machine token may stop sharing (a local kill switch) and undo a
    // stop it made itself, but not one the owner made from an account.
    if sharing
        && by == "machine"
        && !before.sharing
        && before.stopped_by.as_deref() != Some("machine")
    {
        return error(
            StatusCode::FORBIDDEN,
            "sharing was stopped from your account; start it again from your account",
        );
    }
    match relay.directory.set_sharing(&id, sharing, by).await {
        Ok(record) => {
            apply_sharing(&relay, &record);
            if before.sharing != record.sharing {
                audit_sharing(&relay, &record, caller.actor().as_deref());
            }
            Json(view(&relay, &headers, &record, Role::Owner)).into_response()
        }
        Err(e) => directory_error(e),
    }
}

/// Vouches for a machine that registered without proof (S5): only the
/// owner, from an enrolled device (a machine token cannot confirm itself,
/// since the whole point is a second party's say-so).
async fn confirm(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Caller::Machine(_) = caller {
        return error(
            StatusCode::FORBIDDEN,
            "a computer cannot confirm itself; confirm it from an enrolled device",
        );
    }
    if let Err(r) = caller.require_device() {
        return r;
    }
    if let Err(r) = caller.phone_needs_recent_sign_in(&relay) {
        return r;
    }
    let (before, role) = match authorize(&caller, &relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_owner(role) {
        return r;
    }
    if before.confirmed {
        return Json(view(&relay, &headers, &before, Role::Owner)).into_response();
    }
    match relay.directory.confirm(&id).await {
        Ok(record) => {
            relay.devices.audit(
                &record.owner.id,
                AuditEvent::new("machine_confirmed")
                    .device(caller.actor().as_deref())
                    .machine(&record.id),
            );
            Json(view(&relay, &headers, &record, Role::Owner)).into_response()
        }
        Err(e) => directory_error(e),
    }
}

async fn stop_sharing(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    set_sharing(relay, caller, id, headers, false).await
}

async fn start_sharing(
    State(relay): State<Relay>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    set_sharing(relay, caller, id, headers, true).await
}

/// `POST /v1/machines/{id}/leave` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaveReply {
    /// The machine left.
    pub id: String,
    /// The caller's own entries removed from its allowlist and viewers.
    pub removed: Vec<String>,
    /// The team the caller reaches it through: hidden from their listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_team: Option<String>,
}

/// A person takes themself off a machine shared with them: their own
/// `allow` and `viewers` entries go; a machine they reach through a team
/// is hidden from their listing (the team keeps it). Their open streams
/// are cut. The owner's audit log records `share_left`; the caller's
/// records `machine_left`. The owner cannot leave (they delete instead),
/// and a machine token cannot leave on anyone's behalf.
async fn leave(
    State(relay): State<Relay>,
    AccountCaller(who, gate): AccountCaller,
    Path(id): Path<String>,
) -> Response {
    let caller = Caller::Account(who.clone(), gate);
    if let Err(r) = caller.require_device() {
        return r;
    }
    if let Err(r) = caller.phone_needs_recent_sign_in(&relay) {
        return r;
    }
    let (record, role) = match authorize(&caller, &relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if role == Role::Owner {
        return error(
            StatusCode::FORBIDDEN,
            "you own this computer; delete it instead of leaving it",
        );
    }
    let actor = caller.actor();
    let removed = record.entries_of(&who);
    let record = if removed.is_empty() {
        record
    } else {
        match relay.directory.remove_shares(&id, &removed).await {
            Ok(Some(r)) => r,
            Ok(None) => record,
            Err(e) => return directory_error(e),
        }
    };
    // Still reached through a team: hide it from this member's listing.
    let hidden_team = relay
        .machine_role(&record, &who)
        .and_then(|(_, teams)| teams.into_iter().next());
    if hidden_team.is_some() {
        if let Err(e) = relay.directory.hide_for(&id, &who.account).await {
            return directory_error(e);
        }
    }
    let leaver = who.email.clone().unwrap_or_else(|| who.account.clone());
    tracing::info!(machine = %id, account = %crate::ident::tag(&who.account), team = hidden_team.is_some(), "left a shared machine");
    relay.devices.audit(
        &record.owner.id,
        AuditEvent::new("share_left")
            .machine(&id)
            .subject(leaver)
            .detail(match &hidden_team {
                Some(team) => format!("{} (left the team machine; {team} keeps it)", record.name),
                None => record.name.clone(),
            }),
    );
    relay.devices.audit(
        &who.account,
        AuditEvent::new("machine_left")
            .device(actor.as_deref())
            .machine(&id)
            .detail(record.name.clone()),
    );
    // Removed entries lose their streams and tickets; a team member who
    // keeps access through the team is cut once so their open view closes.
    relay.reauthorize(Some(std::slice::from_ref(&id)));
    if let Some(machine) = relay.machine(&id) {
        machine.cut_user(&who.user);
    }
    let reply = LeaveReply {
        id,
        removed,
        hidden_team,
    };
    finish(&relay, &caller, Json(reply).into_response())
}

/// Records allowlist entries added to or removed from `record` in the
/// owner's audit log.
fn audit_allow_changes(
    relay: &Relay,
    record: &MachineRecord,
    before: &[String],
    actor: Option<&str>,
) {
    for added in record.allow.iter().filter(|a| !before.contains(a)) {
        relay.devices.audit(
            &record.owner.id,
            AuditEvent::new("share_added")
                .device(actor)
                .machine(&record.id)
                .subject(added.clone()),
        );
    }
    for removed in before.iter().filter(|b| !record.allow.contains(b)) {
        relay.devices.audit(
            &record.owner.id,
            AuditEvent::new("share_removed")
                .device(actor)
                .machine(&record.id)
                .subject(removed.clone()),
        );
    }
}

fn audit_viewer_changes(
    relay: &Relay,
    record: &MachineRecord,
    before: &[String],
    actor: Option<&str>,
) {
    for added in record.viewers.iter().filter(|a| !before.contains(a)) {
        relay.devices.audit(
            &record.owner.id,
            AuditEvent::new("viewer_added")
                .device(actor)
                .machine(&record.id)
                .subject(added.clone()),
        );
    }
    for removed in before.iter().filter(|b| !record.viewers.contains(b)) {
        relay.devices.audit(
            &record.owner.id,
            AuditEvent::new("viewer_removed")
                .device(actor)
                .machine(&record.id)
                .subject(removed.clone()),
        );
    }
}

fn audit_sharing(relay: &Relay, record: &MachineRecord, actor: Option<&str>) {
    relay.devices.audit(
        &record.owner.id,
        AuditEvent::new(if record.sharing {
            "sharing_started"
        } else {
            "sharing_stopped"
        })
        .device(actor)
        .machine(&record.id),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::RelayConfig;

    fn space(id: &str, owner: &str) -> MachineRecord {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "owner": {"id": owner}, "token_sha256": id,
            "host": "computer-1",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn removing_a_space_writes_nothing_about_an_erased_owner() {
        let relay = Relay::new(RelayConfig::default());
        let bobs = space("space-0001", "bob");
        relay.directory.insert_for_test(bobs.clone());
        let remove = || remove_space(&relay, &bobs, "computer-1", Some("ada".into()));

        // While bob is erased, the Space is left to the erasure.
        let erasing = relay.begin_erase("bob");
        remove().await.unwrap();
        assert!(relay.directory.get("space-0001").is_some());
        assert!(relay.audit_kinds("bob").is_empty());
        drop(erasing);

        remove().await.unwrap();
        assert!(relay.directory.get("space-0001").is_none());
        assert_eq!(relay.audit_kinds("bob"), ["machine_removed"]);

        // Gone since it was read, or registered again by somebody else.
        remove().await.unwrap();
        relay
            .directory
            .insert_for_test(space("space-0001", "carol"));
        remove().await.unwrap();
        assert!(relay.directory.get("space-0001").is_some());
        assert_eq!(relay.audit_kinds("bob"), ["machine_removed"]);
        assert!(relay.audit_kinds("carol").is_empty());
        relay.begin_erase("bob").requests_done().await;
    }
}
