// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pairing requests decided from any enrolled device, a browser included:
//! `POST /v1/devices/requests/lookup` and `/decide`.

use base64::Engine as _;
use cua_relay::devices::{register_message, session_message, DevicePolicy};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::proxies::TrustedProxies;
use cua_relay::server::{Relay, RelayConfig};
use reqwest::StatusCode;
use ring::signature::KeyPair as _;
use serde_json::{json, Value};
use std::sync::Arc;

const ISSUER: &str = "https://auth.test/realms/cua";
const LOOKUP: &str = "/v1/devices/requests/lookup";
const DECIDE: &str = "/v1/devices/requests/decide";
const PHONE_IP: &str = "203.0.113.7";

fn now() -> u64 {
    cua_relay::assertion::now_secs()
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

struct Key {
    pair: ring::signature::EcdsaKeyPair,
    id: String,
}

impl Key {
    fn new() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
        let id = cua_relay::devices::device_id(pair.public_key().as_ref());
        Self { pair, id }
    }

    fn sign(&self, message: &str) -> String {
        let rng = ring::rand::SystemRandom::new();
        b64().encode(self.pair.sign(&rng, message.as_bytes()).unwrap().as_ref())
    }
}

struct Env {
    base: String,
    issuer: FakeIssuer,
    http: reqwest::Client,
}

/// A relay; the test's own socket is a trusted proxy only when `proxied`.
async fn start(proxied: bool) -> Env {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        device_policy: DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        },
        trusted_proxies: TrustedProxies::parse(if proxied { "127.0.0.1" } else { "" }).unwrap(),
        ..RelayConfig::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = relay.serve(listener, std::future::pending()).await;
    });
    Env {
        base,
        issuer,
        http: reqwest::Client::new(),
    }
}

/// Who calls: a user, their device session and the address they come from.
struct Caller<'a> {
    user: &'a str,
    session: &'a str,
    ip: &'a str,
}

impl Env {
    fn sign_in(&self, user: &str, age_secs: u64) {
        self.issuer.set_auth_time(user, (now() - age_secs) as i64);
    }

    async fn post(&self, caller: &Caller<'_>, path: &str, body: Value) -> (StatusCode, Value) {
        let r = self.send(caller, path, body).await;
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }

    async fn send(&self, caller: &Caller<'_>, path: &str, body: Value) -> reqwest::Response {
        let token = self.issuer.token_for_client(
            caller.user,
            Some(&format!("{}@example.com", caller.user)),
            "cua-relay",
            600,
            "cua-account-app",
        );
        let mut r = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("x-forwarded-for", caller.ip)
            .json(&body);
        if !caller.session.is_empty() {
            r = r.header("x-cua-device-session", caller.session);
        }
        r.send().await.unwrap()
    }

    async fn register(&self, user: &str, key: &Key, platform: &str, bootstrap: bool) -> Value {
        let ts = now();
        let caller = Caller {
            user,
            session: "",
            ip: PHONE_IP,
        };
        let body = json!({
            "public_key": b64().encode(key.pair.public_key().as_ref()),
            "name": format!("{user} {platform}"), "platform": platform, "ts": ts,
            "sig": key.sign(&register_message(&key.id, ts)), "bootstrap": bootstrap,
        });
        let (status, v) = self.post(&caller, "/v1/devices", body).await;
        assert!(status.is_success(), "{status} {v}");
        v
    }

    async fn session(&self, user: &str, key: &Key) -> (StatusCode, Value) {
        let ts = now();
        let caller = Caller {
            user,
            session: "",
            ip: PHONE_IP,
        };
        let body = json!({
            "device_id": key.id, "ts": ts, "sig": key.sign(&session_message(&key.id, ts)),
        });
        self.post(&caller, "/v1/devices/session", body).await
    }

    /// Enrolls a device by a fresh sign-in and opens its session.
    async fn enroll(&self, user: &str, platform: &str) -> (Key, String) {
        self.sign_in(user, 0);
        let key = Key::new();
        self.register(user, &key, platform, true).await;
        let (status, v) = self.session(user, &key).await;
        assert!(status.is_success(), "{status} {v}");
        (key, v["session"].as_str().unwrap().to_owned())
    }

    /// A phone of `user` that waits for a decision, and its code.
    async fn waiting_phone(&self, user: &str) -> (Key, String) {
        let key = Key::new();
        let v = self.register(user, &key, "ios", false).await;
        assert_eq!(v["device"]["state"], "pending");
        (key, v["code"].as_str().unwrap().to_owned())
    }

    async fn get(&self, user: &str, session: &str, path: &str) -> Value {
        let token = self.issuer.token_for_client(
            user,
            Some(&format!("{user}@example.com")),
            "cua-relay",
            600,
            "cua-account-app",
        );
        self.http
            .get(format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("x-cua-device-session", session)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// The account's audit events of `kind`.
    async fn audited(&self, user: &str, session: &str, kind: &str) -> Vec<Value> {
        let v = self.get(user, session, "/v1/audit").await;
        let events = v["events"].as_array().unwrap();
        events
            .iter()
            .filter(|e| e["kind"] == kind)
            .cloned()
            .collect()
    }
}

fn decide(code: &str, device: &str, decision: &str) -> Value {
    json!({"code": code, "device_id": device, "decision": decision})
}

fn refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

#[tokio::test]
async fn lookup_describes_the_request_and_changes_nothing() {
    let env = start(true).await;
    let (mac, session) = env.enroll("ada", "macos").await;
    env.enroll("ada", "web").await;
    env.enroll("ada", "android").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let caller = |ip: &'static str| Caller {
        user: "ada",
        session: &session,
        ip,
    };
    // As typed by a person: lower case, spaces for the hyphen.
    let typed = format!(" {} ", code.to_lowercase().replace('-', " "));
    let (status, v) = env
        .post(&caller(PHONE_IP), LOOKUP, json!({"code": typed}))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["device_id"], phone.id);
    assert_eq!(v["name"], "ada ios");
    assert_eq!(v["platform"], "ios");
    assert_eq!(v["class"], "phone");
    let shown = v["fingerprint"].as_str().unwrap().replace(' ', "");
    assert!(phone
        .id
        .starts_with(&format!("dev_{}", shown.to_lowercase())));
    let (asked, ends) = (
        v["requested_at"].as_u64().unwrap(),
        v["expires_at"].as_u64().unwrap(),
    );
    assert_eq!(ends - asked, 600);
    assert!(asked.abs_diff(now()) < 60);
    assert_eq!(v["requester_ip"], PHONE_IP);
    assert_eq!(v["same_ip"], true);
    let machines = v["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1, "no phones or browsers: {v}");
    assert_eq!(machines[0]["device_id"], mac.id);
    assert_eq!(machines[0]["name"], "ada macos");
    assert_eq!(machines[0]["platform"], "macos");
    assert!(machines[0]["last_seen_at"].is_u64());

    let (status, v) = env
        .post(&caller("198.51.100.4"), LOOKUP, json!({"code": code}))
        .await;
    assert_eq!(status, StatusCode::OK, "still there: {v}");
    assert_eq!(v["same_ip"], false);
    refused(
        &env.session("ada", &phone).await,
        StatusCode::FORBIDDEN,
        "reauth_required",
    );
    let (status, v) = env
        .post(
            &caller(PHONE_IP),
            DECIDE,
            decide(&code, &phone.id, "approve"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the code was not used up: {v}");
}

#[tokio::test]
async fn a_forwarded_address_from_an_untrusted_peer_is_ignored() {
    let env = start(false).await;
    let (_, session) = env.enroll("ada", "macos").await;
    let (_, code) = env.waiting_phone("ada").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: "198.51.100.4",
    };
    let (_, v) = env.post(&caller, LOOKUP, json!({"code": code})).await;
    assert_eq!(v["requester_ip"], "127.0.0.1");
    assert_eq!(v["same_ip"], true);
}

#[tokio::test]
async fn both_calls_need_an_enrolled_device_of_the_same_account() {
    let env = start(true).await;
    env.enroll("ada", "macos").await;
    let (_, eve) = env.enroll("eve", "linux").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let no_device = Caller {
        user: "ada",
        session: "",
        ip: PHONE_IP,
    };
    let other = Caller {
        user: "eve",
        session: &eve,
        ip: PHONE_IP,
    };
    for (path, body) in [
        (LOOKUP, json!({"code": code})),
        (DECIDE, decide(&code, &phone.id, "approve")),
    ] {
        let r = env.post(&no_device, path, body.clone()).await;
        refused(&r, StatusCode::FORBIDDEN, "device_not_enrolled");
        // The same answer as for a code that does not exist.
        let theirs = env.post(&other, path, body).await;
        refused(&theirs, StatusCode::NOT_FOUND, "request_not_found");
        let unknown = if path == LOOKUP {
            json!({"code": "ZZZZ-ZZZZ"})
        } else {
            decide("ZZZZ-ZZZZ", &phone.id, "approve")
        };
        assert_eq!(theirs, env.post(&other, path, unknown).await);
    }
}

#[tokio::test]
async fn codes_that_do_not_match_are_limited_per_account() {
    let env = start(true).await;
    let (_, bob) = env.enroll("bob", "web").await;
    let (bobs_phone, bobs_code) = env.waiting_phone("bob").await;
    let (_, session) = env.enroll("ada", "macos").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let caller = |ip: &'static str| Caller {
        user: "ada",
        session: &session,
        ip,
    };
    // A miss of either call counts; a match does not.
    for i in 0..10 {
        let (status, _) = env
            .post(&caller("198.51.100.4"), LOOKUP, json!({"code": code}))
            .await;
        assert_eq!(status, StatusCode::OK);
        let r = if i % 2 == 0 {
            env.post(
                &caller("198.51.100.4"),
                LOOKUP,
                json!({"code": "ZZZZ-ZZZZ"}),
            )
            .await
        } else {
            env.post(
                &caller("198.51.100.4"),
                DECIDE,
                decide("ZZZZ-ZZZZ", &phone.id, "approve"),
            )
            .await
        };
        refused(&r, StatusCode::NOT_FOUND, "request_not_found");
    }
    // Now not even the right code is looked at, from another address too.
    for (ip, path, body) in [
        ("198.51.100.4", LOOKUP, json!({"code": code})),
        ("198.51.100.99", LOOKUP, json!({"code": code})),
        ("198.51.100.99", DECIDE, decide(&code, &phone.id, "approve")),
    ] {
        let r = env.send(&caller(ip), path, body).await;
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let wait: u64 = r.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=61).contains(&wait), "{wait}");
        assert_eq!(r.json::<Value>().await.unwrap()["code"], "rate_limited");
    }
    // Another account behind the same address (the web app's server, a
    // shared NAT) is not affected.
    let bob = Caller {
        user: "bob",
        session: &bob,
        ip: "198.51.100.4",
    };
    let r = env.post(&bob, LOOKUP, json!({"code": "ZZZZ-ZZZZ"})).await;
    refused(&r, StatusCode::NOT_FOUND, "request_not_found");
    let (status, v) = env.post(&bob, LOOKUP, json!({"code": bobs_code})).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, v) = env
        .post(&bob, DECIDE, decide(&bobs_code, &bobs_phone.id, "approve"))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn deciding_needs_a_recent_sign_in_from_a_computer_too() {
    let env = start(true).await;
    let (_, session) = env.enroll("ada", "macos").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: PHONE_IP,
    };
    for decision in ["approve", "deny"] {
        env.sign_in("ada", 700);
        let r = env
            .post(&caller, DECIDE, decide(&code, &phone.id, decision))
            .await;
        refused(&r, StatusCode::FORBIDDEN, "reauth_required");
        // A token that does not say when.
        env.issuer.set_auth_time_claim("ada", Value::Null);
        let r = env
            .post(&caller, DECIDE, decide(&code, &phone.id, decision))
            .await;
        refused(&r, StatusCode::FORBIDDEN, "reauth_required");
    }
    // Looking does not need one, and the request is still open.
    let (status, _) = env.post(&caller, LOOKUP, json!({"code": code})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_code_and_the_device_must_match_and_a_device_cannot_decide_itself() {
    let env = start(true).await;
    let (mac, session) = env.enroll("ada", "macos").await;
    let (one, code) = env.waiting_phone("ada").await;
    let (two, _) = env.waiting_phone("ada").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: PHONE_IP,
    };
    let r = env
        .post(&caller, DECIDE, decide(&code, &mac.id, "approve"))
        .await;
    refused(&r, StatusCode::FORBIDDEN, "self_approval_forbidden");
    for body in [
        decide(&code, &two.id, "approve"),
        decide("ZZZZ-ZZZZ", &one.id, "deny"),
        decide(&code, "dev_000000000000000000000000", "approve"),
    ] {
        let r = env.post(&caller, DECIDE, body).await;
        refused(&r, StatusCode::NOT_FOUND, "request_not_found");
    }
    let r = env
        .post(&caller, DECIDE, decide(&code, &one.id, "maybe"))
        .await;
    assert!(r.0.is_client_error(), "{}", r.0);
    for key in [&one, &two] {
        let r = env.session("ada", key).await;
        refused(&r, StatusCode::FORBIDDEN, "reauth_required");
    }
}

#[tokio::test]
async fn an_approval_enrolls_once_and_is_audited() {
    let env = start(true).await;
    let (mac, session) = env.enroll("ada", "macos").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: "198.51.100.4",
    };
    let (status, v) = env
        .post(&caller, DECIDE, decide(&code, &phone.id, "approve"))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["decision"], "approved");
    assert_eq!(v["device_id"], phone.id);
    assert_eq!(v["device"]["state"], "enrolled");
    assert_eq!(v["device"]["enrolled_by"], mac.id);
    let (status, _) = env.session("ada", &phone).await;
    assert_eq!(status, StatusCode::OK);
    for decision in ["approve", "deny"] {
        let r = env
            .post(&caller, DECIDE, decide(&code, &phone.id, decision))
            .await;
        refused(&r, StatusCode::NOT_FOUND, "request_not_found");
    }
    let events = env.audited("ada", &session, "device_approved").await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["device"], mac.id);
    assert_eq!(events[0]["subject"], phone.id);
    assert_eq!(
        events[0]["detail"],
        "client=cua-account-app; ip=198.51.100.4"
    );
}

#[tokio::test]
async fn a_denial_is_told_to_the_device_and_lasts_until_it_asks_again() {
    let env = start(true).await;
    let (mac, session) = env.enroll("ada", "macos").await;
    let (phone, code) = env.waiting_phone("ada").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: PHONE_IP,
    };
    let (status, v) = env
        .post(&caller, DECIDE, decide(&code, &phone.id, "deny"))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"decision": "denied", "device_id": phone.id}));
    let r = env.session("ada", &phone).await;
    refused(&r, StatusCode::FORBIDDEN, "device_denied");
    assert_eq!(r.1["error"], "This pairing request was denied.");
    // Neither call approves it any more.
    let r = env
        .post(&caller, DECIDE, decide(&code, &phone.id, "approve"))
        .await;
    refused(&r, StatusCode::NOT_FOUND, "request_not_found");
    let r = env
        .post(
            &caller,
            "/v1/devices/approve",
            json!({"device_id": phone.id}),
        )
        .await;
    refused(&r, StatusCode::FORBIDDEN, "device_denied");
    let v = env.get("ada", &session, "/v1/devices").await;
    assert_eq!(v["devices"].as_array().unwrap().len(), 1, "{v}");
    let events = env.audited("ada", &session, "device_denied").await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["device"], mac.id);
    assert_eq!(events[0]["subject"], phone.id);
    assert_eq!(
        events[0]["detail"],
        "client=cua-account-app; ip=203.0.113.7"
    );
    // Trying again asks anew.
    let v = env.register("ada", &phone, "ios", false).await;
    let code = v["code"].as_str().unwrap();
    let r = env.session("ada", &phone).await;
    refused(&r, StatusCode::FORBIDDEN, "reauth_required");
    let (status, v) = env
        .post(&caller, DECIDE, decide(code, &phone.id, "approve"))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(env.session("ada", &phone).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_phone_may_decide_a_phone_but_not_approve_a_computer() {
    let env = start(true).await;
    env.enroll("ada", "macos").await;
    // A computer that waits, then a phone (no phone support needed to decide).
    let computer = Key::new();
    let v = env.register("ada", &computer, "linux", false).await;
    let code = v["code"].as_str().unwrap().to_owned();
    let (_, session) = env.enroll("ada", "ios").await;
    let caller = Caller {
        user: "ada",
        session: &session,
        ip: PHONE_IP,
    };
    let r = env
        .post(&caller, DECIDE, decide(&code, &computer.id, "approve"))
        .await;
    refused(&r, StatusCode::FORBIDDEN, "device_forbidden");
    let (phone, code) = env.waiting_phone("ada").await;
    let (status, v) = env
        .post(&caller, DECIDE, decide(&code, &phone.id, "approve"))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
}
