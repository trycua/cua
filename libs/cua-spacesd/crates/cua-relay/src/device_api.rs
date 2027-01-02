// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Device enrollment API (account mode), see [`crate::devices`]:
//!
//! - `POST   /v1/devices`          register this device (proof of its key);
//!   enrolls it right after a fresh sign-in, else returns a one-time code.
//!   An enrollment replaces older devices of the same machine.
//! - `POST   /v1/devices/session`  signed timestamp -> device session token.
//! - `POST   /v1/devices/approve`  from an enrolled device: approve a
//!   pending or expired device by code or id (a `dev_…` code is an id).
//! - `POST   /v1/devices/requests/lookup`  what is waiting with a one-time
//!   code (enrolled device; read-only).
//! - `POST   /v1/devices/requests/decide`  approve or deny it (enrolled
//!   device, sign-in made in the last ten minutes).
//! - `GET    /v1/devices`          the account's devices.
//! - `PATCH  /v1/devices/{id}`     rename (enrolled device).
//! - `DELETE /v1/devices/{id}`     revoke (enrolled device).
//! - `GET    /v1/audit`            the account's audit log.
//!
//! Every call carries the account token; machine tokens are refused.

// Handlers short-circuit with ready-made responses.
#![allow(clippy::result_large_err)]

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::assertion::now_secs;
use crate::auth_log::{self, Reason, Route, TokenFacts};
use crate::devices::{
    AuditEvent, Decision, DeviceError, DeviceRecord, DeviceState, Registration,
    DEVICE_SESSION_HEADER, ENROLLMENT_HEADER,
};
use crate::directory::{MachineRecord, Role};
use crate::oidc::Identity;
use crate::server::{account_token, bearer, Relay};
use crate::viewer::client_network;

/// Whether a registration is a phone's: it says so, or its token was issued
/// to the phone app's client. Only while the relay has phone support on (a
/// relay without it records nothing about phones).
fn is_phone_registration(relay: &Relay, who: &Identity, platform: &str) -> bool {
    let Some(push) = &relay.config.push else {
        return crate::phone::platform_is_phone(platform);
    };
    crate::phone::platform_is_phone(platform)
        || who
            .azp
            .as_deref()
            .is_some_and(|a| push.phone_clients().iter().any(|c| c == a))
}

/// How an account request's device stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// An enrolled device (its id) holds a live session.
    Device(String),
    /// No enrolled device, let through during the migration grace period.
    Grace,
    /// Device enrollment is off on this relay.
    Off,
}

impl Gate {
    /// The enrolled device, if any.
    pub fn device(&self) -> Option<&str> {
        match self {
            Gate::Device(id) => Some(id),
            Gate::Grace | Gate::Off => None,
        }
    }
}

/// What a phone is told by a relay without phone support.
pub const PHONE_SUPPORT_OFF: &str = "this relay does not serve phones";

/// The error an unenrolled device gets once the grace period is over.
pub const NOT_ENROLLED: &str =
    "this device is not enrolled for your cua.ai account: sign in again (`cua auth login`) to enroll it, run `cua devices enroll`, or approve it from the Cua Spaces app on an enrolled device";

/// Checks the device behind an account request: an enrolled device's live
/// session, else (during the grace period) a flagged pass, else an error.
pub fn gate(relay: &Relay, session: Option<&str>, who: &Identity) -> Result<Gate, String> {
    if !relay.config.device_enrollment || relay.config.oidc.is_none() {
        return Ok(Gate::Off);
    }
    if let Some(device) = session.and_then(|t| relay.devices.session_device(&who.account, t)) {
        // A phone is served only by a relay that has phone support on.
        if !relay.config.push.as_ref().is_some_and(|p| p.phones())
            && relay.devices.is_phone(&device)
        {
            return Err(PHONE_SUPPORT_OFF.into());
        }
        return Ok(Gate::Device(device));
    }
    if relay.devices.in_grace(now_secs()) {
        relay.devices.audit_throttled(
            &format!("unenrolled:{}:{}", who.account, who.user),
            &who.account,
            AuditEvent::new("unenrolled_access").subject(subject_of(who)),
        );
        return Ok(Gate::Grace);
    }
    Err(NOT_ENROLLED.into())
}

/// Whether a client [`gate`] let in as `device` still would be: what a
/// connection that takes a while to join checks again.
pub(crate) fn still_admitted(relay: &Relay, account: &str, device: Option<&str>) -> bool {
    if !relay.config.device_enrollment || relay.config.oidc.is_none() {
        return true;
    }
    match device {
        Some(id) => {
            relay.devices.is_enrolled(id)
                && relay.devices.get(id).is_some_and(|d| d.account == account)
        }
        None => relay.devices.in_grace(now_secs()),
    }
}

/// The device session a request carries.
pub fn session_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(DEVICE_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Tells a client let through by the grace period that enrollment is
/// required, and from when.
pub fn flag_grace(relay: &Relay, headers: &mut HeaderMap) {
    if let Ok(v) = HeaderValue::from_str(&format!(
        "required; enforce-after={}",
        relay.devices.enforce_after()
    )) {
        headers.insert(ENROLLMENT_HEADER, v);
    }
}

fn subject_of(who: &Identity) -> String {
    who.email.clone().unwrap_or_else(|| who.user.clone())
}

/// Records a client reaching `machine` in the accessor's audit log and, for
/// a shared machine, in the owner's (throttled per device and machine).
pub fn record_access(
    relay: &Relay,
    gate: &Gate,
    who: &Identity,
    machine: &MachineRecord,
    role: Role,
) {
    let actor = gate.device().unwrap_or(&who.user).to_owned();
    let mut event = AuditEvent::new("machine_access")
        .device(gate.device())
        .machine(&machine.id)
        .detail(role.as_str());
    if matches!(gate, Gate::Grace) {
        event = event.subject("unenrolled device");
    }
    relay.devices.audit_throttled(
        &format!("access:{}:{actor}:{}", who.account, machine.id),
        &who.account,
        event,
    );
    if matches!(role, Role::Shared | Role::Viewer) {
        relay.devices.audit_throttled(
            &format!("shared:{}:{actor}:{}", machine.owner.id, machine.id),
            &machine.owner.id,
            AuditEvent::new("shared_access")
                .machine(&machine.id)
                .subject(subject_of(who)),
        );
    }
}

/// A device as the API shows it (no key material or code hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    /// `dev_…`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// `pending`, `enrolled`, `expired` or `revoked`.
    pub state: DeviceState,
    /// Registration time.
    pub created_at: u64,
    /// Last enrollment.
    pub enrolled_at: Option<u64>,
    /// Re-verification due at.
    pub enrolled_until: Option<u64>,
    /// Approving device, or the bootstrap kind.
    pub enrolled_by: Option<String>,
    /// Last session.
    pub last_seen: Option<u64>,
    /// Revocation time.
    pub revoked_at: Option<u64>,
    /// When a pending code expires.
    pub code_expires: Option<u64>,
    /// The caller's own device.
    #[serde(default)]
    pub current: bool,
    /// Operating system the device reported.
    #[serde(default)]
    pub platform: String,
    /// A phone (a smaller kind of device, see [`crate::phone`]).
    #[serde(default)]
    pub phone: bool,
    /// What the device states it can host for the pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<crate::phone::Capabilities>,
}

fn view(d: &DeviceRecord, current: Option<&str>) -> DeviceView {
    DeviceView {
        id: d.id.clone(),
        name: d.name.clone(),
        state: d.state(now_secs()),
        created_at: d.created_at,
        enrolled_at: d.enrolled_at,
        enrolled_until: d.enrolled_until,
        enrolled_by: d.enrolled_by.clone(),
        last_seen: d.last_seen,
        revoked_at: d.revoked_at,
        code_expires: d.code_expires.filter(|e| *e > now_secs()),
        current: current == Some(d.id.as_str()),
        platform: d.platform.clone(),
        phone: d.is_phone(),
        capabilities: d.capabilities.clone(),
    }
}

pub(crate) fn routes() -> Router<Relay> {
    Router::new()
        .route("/v1/devices", get(list).post(register))
        .route("/v1/devices/session", post(session))
        .route("/v1/devices/approve", post(approve))
        .route("/v1/devices/requests/lookup", post(lookup_request))
        .route("/v1/devices/requests/decide", post(decide_request))
        .route("/v1/devices/revoke-phones", post(revoke_phones))
        .route("/v1/devices/{id}", patch(rename).delete(revoke))
        .route("/v1/audit", get(audit))
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({"error": message.into(), "code": code})),
    )
        .into_response()
}

/// Whether the token comes from a sign-in made in the last ten minutes: the
/// proof a person, not just a stolen session, is behind a sensitive call from
/// a phone.
pub(crate) fn stepped_up(who: &Identity) -> bool {
    const FRESH_SECS: u64 = 600;
    who.auth_time
        .is_some_and(|t| now_secs().saturating_sub(t) <= FRESH_SECS && t <= now_secs() + 60)
}

/// What a phone is told when it changes who a computer is shared with, removes or
/// hides one, or adds one, on a sign-in that is not recent.
pub const PHONE_NEEDS_SIGN_IN: &str =
    "changing your computers from a phone needs you to sign in again just now";

/// The account's control plane from a phone: a phone whose sign-in is not recent
/// (a stolen phone with a refreshed token has none) may not reshare, stop sharing,
/// remove or confirm a computer, or mint a pairing code. The same rule as approving
/// or revoking a device. `Ok` for a computer, and for a phone that just signed in.
pub(crate) fn phone_needs_recent_sign_in(
    relay: &Relay,
    who: &Identity,
    device: Option<&str>,
) -> Result<(), Response> {
    let is_phone = device.is_some_and(|d| relay.devices.is_phone(d));
    if is_phone && !stepped_up(who) {
        if let Some(d) = device {
            relay.devices.audit_throttled(
                &format!("mobile_denied:{d}:control_plane"),
                &who.account,
                crate::devices::AuditEvent::new("mobile_denied")
                    .device(Some(d))
                    .detail("control plane without a recent sign-in"),
            );
        }
        return Err(error(
            StatusCode::FORBIDDEN,
            "recent_sign_in_needed",
            PHONE_NEEDS_SIGN_IN,
        ));
    }
    Ok(())
}

/// With phone support on, one account may make only so many enrollment calls
/// a minute (a phone that retries in a loop, or a stolen token trying keys), counted
/// apart for a fresh sign-in and an old one.
fn too_many_calls(relay: &Relay, who: &Identity) -> Option<Response> {
    relay.config.push.as_ref()?;
    // Calls made on a stale sign-in (what a stolen token has) count apart from those on a fresh one,
    // so a thief's flood cannot use up the owner's allowance.
    let wait = relay
        .viewer_limits()
        .device_call(&format!("{}|{}", who.account, stepped_up(who)))
        .err()?;
    Some(rate_limited(
        wait,
        "too many requests from this account; try again in a minute",
    ))
}

fn rate_limited(wait: std::time::Duration, message: &str) -> Response {
    let mut r = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message);
    if let Ok(v) = HeaderValue::from_str(&wait.as_secs().saturating_add(1).to_string()) {
        r.headers_mut().insert(axum::http::header::RETRY_AFTER, v);
    }
    r
}

/// The `code` of a refusal because the calling device's key was revoked or
/// replaced: the app makes a new key, registering this one again is no use.
pub const DEVICE_REVOKED: &str = "device_revoked";

/// The `code` of a refusal that a new sign-in lifts: the app has the person
/// sign in again and retries.
pub const REAUTH_REQUIRED: &str = "reauth_required";

/// The `code` a device gets when someone denied its pairing request.
pub const DEVICE_DENIED: &str = "device_denied";

fn device_error(e: DeviceError) -> Response {
    let (status, code) = match &e {
        DeviceError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid"),
        DeviceError::Proof(_) => (StatusCode::UNAUTHORIZED, "device_proof"),
        DeviceError::Forbidden(_) => (StatusCode::FORBIDDEN, "device_forbidden"),
        DeviceError::Revoked(_) => (StatusCode::FORBIDDEN, DEVICE_REVOKED),
        DeviceError::ReauthRequired(_) => (StatusCode::FORBIDDEN, REAUTH_REQUIRED),
        DeviceError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        DeviceError::CodeNotFound => (StatusCode::NOT_FOUND, "code_not_found"),
        DeviceError::RequestNotFound => (StatusCode::NOT_FOUND, "request_not_found"),
        DeviceError::CodeExpired => (StatusCode::NOT_FOUND, "code_expired"),
        DeviceError::SelfApproval => (StatusCode::FORBIDDEN, "self_approval_forbidden"),
        DeviceError::Denied => (StatusCode::FORBIDDEN, DEVICE_DENIED),
        DeviceError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
        DeviceError::TooManyProofs => {
            return rate_limited(std::time::Duration::from_secs(60), &e.to_string());
        }
        DeviceError::Storage(_) => {
            tracing::error!(error = %e, "device storage error");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage",
                "internal server error",
            );
        }
    };
    error(status, code, e.to_string())
}

/// Logs a device-proof 401 (other device errors are not 401s). `ts` is the
/// proof's timestamp, for the clock skew of a stale proof.
fn log_proof_failure(headers: &HeaderMap, e: &DeviceError, ts: u64) {
    let DeviceError::Proof(message) = e else {
        return;
    };
    let (reason, skew) = match message.as_str() {
        crate::devices::PROOF_STALE => (
            Reason::DeviceProofStale,
            Some(ts as i64 - now_secs() as i64),
        ),
        crate::devices::PROOF_REPLAYED => (Reason::DeviceProofReplayed, None),
        _ => (Reason::DeviceProofBadSignature, None),
    };
    let facts = TokenFacts {
        clock_skew_secs: skew,
        ..TokenFacts::default()
    };
    auth_log::rejected(headers, Route::Devices, reason, Some(&facts));
}

/// The account behind the request (machine tokens are refused).
pub(crate) async fn account(relay: &Relay, headers: &HeaderMap) -> Result<Identity, Response> {
    let Some(oidc) = &relay.config.oidc else {
        return Err(error(
            StatusCode::NOT_FOUND,
            "not_found",
            "account mode is not enabled on this relay",
        ));
    };
    if !relay.config.device_enrollment {
        return Err(error(
            StatusCode::NOT_FOUND,
            "not_found",
            "device enrollment is off on this relay",
        ));
    }
    if bearer(headers, "authorization")
        .is_some_and(|t| t.starts_with(crate::directory::MACHINE_TOKEN_PREFIX))
    {
        return Err(error(
            StatusCode::FORBIDDEN,
            "machine_token",
            "computer tokens cannot manage devices",
        ));
    }
    let Some(token) = account_token(headers) else {
        auth_log::rejected(headers, Route::Devices, Reason::MissingToken, None);
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "missing account token",
        ));
    };
    relay.account_for_token(oidc, token).await.map_err(|e| {
        auth_log::rejected(headers, Route::Devices, e.reason, Some(&e.facts));
        error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            e.client_message(),
        )
    })
}

struct Account(Identity);

impl FromRequestParts<Relay> for Account {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        account(state, &parts.headers).await.map(Self)
    }
}

/// The address a request came from: the socket peer, or the client a trusted
/// proxy forwarded (`X-Forwarded-For` from anyone else is ignored).
struct ClientIp(Option<IpAddr>);

impl FromRequestParts<Relay> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let xff = parts.headers.get_all("x-forwarded-for");
        Ok(Self(peer.map(|c| {
            state
                .config
                .trusted_proxies
                .client_ip(c.0.ip(), xff.iter().filter_map(|v| v.to_str().ok()))
        })))
    }
}

/// The caller's enrolled device (required for changes).
pub(crate) fn enrolled(
    relay: &Relay,
    headers: &HeaderMap,
    who: &Identity,
) -> Result<String, Response> {
    session_header(headers)
        .and_then(|t| relay.devices.session_device(&who.account, t))
        .ok_or_else(|| {
            error(
                StatusCode::FORBIDDEN,
                "device_not_enrolled",
                "do this from an enrolled device",
            )
        })
}

#[derive(Deserialize)]
struct RegisterBody {
    public_key: String,
    #[serde(default)]
    name: String,
    /// Operating system the device reports (`macos`, `windows`, `linux`).
    #[serde(default)]
    platform: String,
    /// A stable id of the machine the device runs on (a hash of its
    /// hardware or install identity), so a new key of the same machine
    /// replaces the old record.
    #[serde(default)]
    machine_id: Option<String>,
    ts: u64,
    sig: String,
    #[serde(default)]
    bootstrap: bool,
    /// What the device can host for the pool (a phone: nothing today). Additive
    /// and versioned.
    #[serde(default)]
    capabilities: Option<crate::phone::Capabilities>,
}

async fn register(
    State(relay): State<Relay>,
    Account(who): Account,
    client: ClientIp,
    headers: HeaderMap,
    Json(body): Json<RegisterBody>,
) -> Response {
    if let Some(r) = too_many_calls(&relay, &who) {
        return r;
    }
    if let Some(c) = &body.capabilities {
        if let Err(message) = c.check() {
            return error(StatusCode::BAD_REQUEST, "invalid_capabilities", message);
        }
    }
    let client_ip = client.0.map(|ip| ip.to_string());
    match relay
        .devices
        .register(&Registration {
            account: &who.account,
            user: &who.user,
            public_key: &body.public_key,
            name: &body.name,
            platform: &body.platform,
            machine_id: body.machine_id.as_deref(),
            ts: body.ts,
            sig: &body.sig,
            bootstrap: body.bootstrap,
            auth_time: who.auth_time,
            // The validator keeps an email only when the issuer verified it.
            email_verified: who.email.is_some(),
            mfa: who.mfa,
            phone: is_phone_registration(&relay, &who, &body.platform),
            capabilities: body.capabilities.clone(),
            client_ip: client_ip.as_deref(),
        })
        .await
    {
        Ok(r) => {
            let state = r.device.state(now_secs());
            if !r.superseded.is_empty() {
                relay.drop_revoked_devices(&who.account);
            }
            tracing::info!(account = %crate::ident::tag(&who.account), device = %r.device.id, ?state, superseded = ?r.superseded, "device registered");
            Json(serde_json::json!({
                "device": view(&r.device, Some(&r.device.id)),
                "code": r.code,
                "superseded": r.superseded,
                "enforce_after": relay.devices.enforce_after(),
                "ttl_secs": relay.devices.policy().ttl_secs,
            }))
            .into_response()
        }
        Err(e) => {
            log_proof_failure(&headers, &e, body.ts);
            device_error(e)
        }
    }
}

#[derive(Deserialize)]
struct SessionBody {
    device_id: String,
    ts: u64,
    sig: String,
}

async fn session(
    State(relay): State<Relay>,
    Account(who): Account,
    headers: HeaderMap,
    Json(body): Json<SessionBody>,
) -> Response {
    if let Some(r) = too_many_calls(&relay, &who) {
        return r;
    }
    // The session journal and the devices file are written by their
    // writer threads; this only awaits them (CUA-2323, CUA-4413).
    let opened = relay
        .devices
        .open_session(&who.account, &body.device_id, body.ts, &body.sig)
        .await;
    match opened {
        Ok((token, expires)) => Json(serde_json::json!({
            "session": token,
            "expires_at": expires,
            "device": relay.devices.get(&body.device_id).map(|d| view(&d, Some(&d.id))),
        }))
        .into_response(),
        Err(e) => {
            log_proof_failure(&headers, &e, body.ts);
            device_error(e)
        }
    }
}

#[derive(Deserialize)]
struct ApproveBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
}

async fn approve(
    State(relay): State<Relay>,
    Account(who): Account,
    headers: HeaderMap,
    Json(body): Json<ApproveBody>,
) -> Response {
    if let Some(r) = too_many_calls(&relay, &who) {
        return r;
    }
    let approver = match enrolled(&relay, &headers, &who) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match relay
        .devices
        .approve(
            &who.account,
            &approver,
            body.code.as_deref(),
            body.device_id.as_deref(),
            stepped_up(&who),
        )
        .await
    {
        Ok(d) => {
            // Approving a new key of a computer replaces its old device.
            relay.drop_revoked_devices(&who.account);
            tracing::info!(account = %crate::ident::tag(&who.account), device = %d.id, approver = %approver, "device approved");
            Json(serde_json::json!({ "device": view(&d, Some(&approver)) })).into_response()
        }
        Err(e) => device_error(e),
    }
}

#[derive(Deserialize)]
struct LookupBody {
    code: String,
}

#[derive(Deserialize)]
struct DecideBody {
    code: String,
    device_id: String,
    decision: Decision,
}

/// What the person deciding sees about the device that asks.
#[derive(Serialize)]
struct RequestView {
    device_id: String,
    name: String,
    platform: String,
    /// `phone` or `computer`.
    class: &'static str,
    fingerprint: Option<String>,
    requested_at: u64,
    expires_at: u64,
    requester_ip: Option<String>,
    /// The request came from the caller's address (IPv6: its /64).
    same_ip: bool,
    /// The account's computers (no phones, no web browsers).
    machines: Vec<ComputerView>,
}

#[derive(Serialize)]
struct ComputerView {
    device_id: String,
    name: String,
    platform: String,
    last_seen_at: Option<u64>,
}

/// Counts one try of a pairing code; a 429 when the account missed too often.
fn code_try(relay: &Relay, who: &Identity) -> Result<(), Response> {
    relay
        .viewer_limits()
        .code_try(&who.account)
        .map_err(|wait| {
            rate_limited(
                wait,
                "too many pairing codes that did not match; try again in a minute",
            )
        })
}

/// Whether `result` says the code or device did not match a waiting request.
fn missed<T>(result: &Result<T, DeviceError>) -> bool {
    matches!(
        result,
        Err(DeviceError::RequestNotFound | DeviceError::CodeExpired)
    )
}

async fn lookup_request(
    State(relay): State<Relay>,
    Account(who): Account,
    client: ClientIp,
    headers: HeaderMap,
    Json(body): Json<LookupBody>,
) -> Response {
    if let Some(r) = too_many_calls(&relay, &who) {
        return r;
    }
    if let Err(r) = enrolled(&relay, &headers, &who) {
        return r;
    }
    if let Err(r) = code_try(&relay, &who) {
        return r;
    }
    let found = relay.devices.waiting_request(&who.account, &body.code);
    if !missed(&found) {
        relay.viewer_limits().code_matched(&who.account);
    }
    let request = match found {
        Ok(r) => r,
        Err(e) => return device_error(e),
    };
    let requested_from: Option<IpAddr> = request
        .requested_ip
        .as_deref()
        .and_then(|ip| ip.parse().ok());
    let same_ip = requested_from
        .zip(client.0)
        .is_some_and(|(a, b)| client_network(a) == client_network(b));
    Json(RequestView {
        class: if request.device.is_phone() {
            "phone"
        } else {
            "computer"
        },
        fingerprint: crate::devices::fingerprint(&request.device.public_key),
        device_id: request.device.id,
        name: request.device.name,
        platform: request.device.platform,
        requested_at: request.requested_at,
        expires_at: request.expires_at,
        requester_ip: request.requested_ip,
        same_ip,
        machines: relay
            .devices
            .computers(&who.account)
            .into_iter()
            .map(|d| ComputerView {
                device_id: d.id,
                name: d.name,
                platform: d.platform,
                last_seen_at: d.last_seen,
            })
            .collect(),
    })
    .into_response()
}

async fn decide_request(
    State(relay): State<Relay>,
    Account(who): Account,
    client: ClientIp,
    headers: HeaderMap,
    Json(body): Json<DecideBody>,
) -> Response {
    if let Some(r) = too_many_calls(&relay, &who) {
        return r;
    }
    let approver = match enrolled(&relay, &headers, &who) {
        Ok(d) => d,
        Err(r) => return r,
    };
    // From any device, not just a phone: a session left open must not be able
    // to add a device.
    if !stepped_up(&who) {
        return device_error(DeviceError::ReauthRequired(
            "deciding a pairing request needs you to sign in again just now".into(),
        ));
    }
    let target = body.device_id.trim();
    if approver == target {
        return device_error(DeviceError::SelfApproval);
    }
    if let Err(r) = code_try(&relay, &who) {
        return r;
    }
    let via = format!(
        "client={}; ip={}",
        who.azp.as_deref().unwrap_or("unknown"),
        client
            .0
            .map_or_else(|| "unknown".into(), |ip| ip.to_string()),
    );
    let decided = relay
        .devices
        .decide(
            &who.account,
            &approver,
            target,
            &body.code,
            body.decision,
            &via,
        )
        .await;
    if !missed(&decided) {
        relay.viewer_limits().code_matched(&who.account);
    }
    let device = match decided {
        Ok(d) => d,
        Err(e) => return device_error(e),
    };
    tracing::info!(account = %crate::ident::tag(&who.account), device = %device.id, approver = %approver, decision = ?body.decision, "pairing request decided");
    match body.decision {
        Decision::Approve => {
            // Approving a new key of a computer replaces its old device.
            relay.drop_revoked_devices(&who.account);
            Json(serde_json::json!({
                "decision": "approved",
                "device_id": device.id,
                "device": view(&device, Some(&approver)),
            }))
            .into_response()
        }
        Decision::Deny => Json(serde_json::json!({
            "decision": "denied",
            "device_id": device.id,
        }))
        .into_response(),
    }
}

async fn list(State(relay): State<Relay>, Account(who): Account, headers: HeaderMap) -> Response {
    let current = match gate(&relay, session_header(&headers), &who) {
        Ok(g) => g.device().map(str::to_owned),
        Err(m) => return error(StatusCode::FORBIDDEN, "device_not_enrolled", m),
    };
    let devices: Vec<_> = relay
        .devices
        .list(&who.account)
        .iter()
        // A denied request is over; shipped clients would offer to approve it.
        .filter(|d| !relay.devices.is_denied(&d.id))
        .map(|d| view(d, current.as_deref()))
        .collect();
    Json(serde_json::json!({
        "devices": devices,
        "enforce_after": relay.devices.enforce_after(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn rename(
    State(relay): State<Relay>,
    Account(who): Account,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RenameBody>,
) -> Response {
    let actor = match enrolled(&relay, &headers, &who) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match relay
        .devices
        .rename(&who.account, &actor, &id, &body.name)
        .await
    {
        Ok(d) => Json(view(&d, Some(&actor))).into_response(),
        Err(e) => device_error(e),
    }
}

async fn revoke(
    State(relay): State<Relay>,
    Account(who): Account,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let actor = match enrolled(&relay, &headers, &who) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match relay
        .devices
        .revoke(&who.account, &actor, &id, stepped_up(&who))
        .await
    {
        Ok(d) => {
            relay.drop_revoked_devices(&who.account);
            // Open streams and outstanding tickets of the revoked device's
            // user end too (tickets don't say which device they were minted
            // on; the user's other devices reconnect). No one else is cut.
            if d.is_phone() {
                // Only the phones' streams: the account's computers keep theirs.
                relay.cut_phones(&d.user);
            } else {
                relay.cut_account(&d.user, None);
            }
            // A revoked phone stops getting alerts too (approval prompts
            // included).
            if let Some(push) = &relay.config.push {
                let _ = push.hub.registry.unregister(&who.account, &d.id);
            }
            tracing::info!(account = %crate::ident::tag(&who.account), device = %d.id, "device revoked");
            Json(view(&d, Some(&actor))).into_response()
        }
        Err(e) => device_error(e),
    }
}

/// The kill switch for the account's phones: every phone is revoked at once
/// (its sessions, its viewer tickets, its alerts). Asked from a computer, or
/// from a phone with a sign-in made just now, like any revoke of another
/// device.
async fn revoke_phones(
    State(relay): State<Relay>,
    Account(who): Account,
    headers: HeaderMap,
) -> Response {
    let actor = match enrolled(&relay, &headers, &who) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let mut revoked = Vec::new();
    for d in relay.devices.list(&who.account) {
        if !d.is_phone() || d.revoked_at.is_some() {
            continue;
        }
        match relay
            .devices
            .revoke(&who.account, &actor, &d.id, stepped_up(&who))
            .await
        {
            Ok(d) => {
                relay.drop_revoked_devices(&who.account);
                if d.is_phone() {
                    // Only the phones' streams: the account's computers keep theirs.
                    relay.cut_phones(&d.user);
                } else {
                    relay.cut_account(&d.user, None);
                }
                if let Some(push) = &relay.config.push {
                    let _ = push.hub.registry.unregister(&who.account, &d.id);
                }
                revoked.push(d.id);
            }
            // A phone that asks without a fresh sign-in stops at the first
            // refusal, with the reason; the ones already revoked stay so.
            Err(e) => return device_error(e),
        }
    }
    tracing::info!(account = %crate::ident::tag(&who.account), phones = revoked.len(), "phones revoked");
    Json(serde_json::json!({ "revoked": revoked })).into_response()
}

#[derive(Deserialize)]
struct AuditQuery {
    #[serde(default)]
    limit: Option<usize>,
    /// `jsonl` (S9): the full retained chain, one entry per line
    /// (`application/x-ndjson`), for export to a SIEM or backup instead of
    /// the default single JSON object. The default format is unchanged.
    #[serde(default)]
    format: Option<String>,
}

/// Largest export a single request returns (S9): the account's whole
/// retained chain, since [`crate::devices::AUDIT_LIMIT`] bounds how much
/// there ever is to export.
const MAX_AUDIT_EXPORT: usize = crate::devices::AUDIT_LIMIT;

async fn audit(
    State(relay): State<Relay>,
    Account(who): Account,
    headers: HeaderMap,
    Query(q): Query<AuditQuery>,
) -> Response {
    if let Err(m) = gate(&relay, session_header(&headers), &who) {
        return error(StatusCode::FORBIDDEN, "device_not_enrolled", m);
    }
    let jsonl = q.format.as_deref() == Some("jsonl");
    let limit = q
        .limit
        .unwrap_or(if jsonl { MAX_AUDIT_EXPORT } else { 200 })
        .min(MAX_AUDIT_EXPORT);
    let events = relay.devices.audit_log(&who.account, limit);
    if jsonl {
        let mut body = String::new();
        for e in &events {
            body.push_str(&serde_json::to_string(e).unwrap_or_default());
            body.push('\n');
        }
        return (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "application/x-ndjson; charset=utf-8",
            )],
            body,
        )
            .into_response();
    }
    Json(serde_json::json!({ "events": events })).into_response()
}
