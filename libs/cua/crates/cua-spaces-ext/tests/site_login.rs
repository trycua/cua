// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `request_site_login` through the daemon's real Keyvault backend and the
//! Spaces MCP server, against an in-process mock spacesd.
//!
//! It proves the wiring end to end on the host side: saved passwords import
//! from a synthetic Chrome profile (decrypted with Chrome's own scheme), the
//! tool files a request and never fills without the user's answer, a denial
//! refuses and types nothing, and an approval reaches the Space's cua-driver
//! (without one the fill fails there, audited). The password crosses only
//! sealed to the Space's own key, on every route, and a Space that cannot
//! open it is refused whatever the caller asks for. The real fill against a real browser is the opt-in Docker e2e
//! (`tests/e2e/run-site-login-e2e.sh`).
//!
//! Host-safe: the vault is a passphrase vault in a temp dir, presence is a
//! fake, the Chrome profile lives in a temp home read through a `FakeHost`
//! (its "Keychain" is a scripted answer), and the target is a mock.
#![cfg(unix)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_keyvault::CallerIdentity;
use cua_keyvault::broker::{FakePresence, InitRequest, PasswordImportSpec};
use cua_machine_seal::{MachineKeypair, ReplayGuard, SealedEnvelope, guest_id, purpose};
use cua_spaces::Spaces;
use cua_spaces::mcp::McpServer;
use cua_spaces_ext::daemon::keyvault::{DaemonBackend, Keyvault};
use cua_spaces_ext::teleport::AppSessions;
use cua_spacesd_client::testing::{MockAuth, MockDriverCall, MockServer};
use cua_teleport::passwords::{MAC_SAFE_STORAGE, encrypt_for_tests, write_login_data_for_tests};
use cua_teleport::{FakeHost, HostOutput, Platform};
use serde_json::{Value, json};

const PASSWORD: &str = "s3cret-Pa55";
const SAFE_STORAGE: &str = "synthetic-safe-storage";
const USER: &str = "ada@example.test";
const ORIGIN: &str = "http://login.example.test:8000";
const URL: &str = "http://login.example.test:8000/";
/// What the mock guest's OS calls itself.
const OS_IDENTITY: &str = "0e499f8038b24ee29a5185340af7be5e";

/// A temp home holding a Chrome profile with one saved login for the test
/// site, encrypted the way Chrome on this platform does, and a FakeHost that
/// answers the Safe Storage Keychain read with a synthetic secret.
fn synthetic_chrome() -> (tempfile::TempDir, Arc<FakeHost>) {
    let home = tempfile::tempdir().unwrap();
    let platform = Platform::current();
    let profile = home
        .path()
        .join(cua_teleport::layout::chrome::user_data_dir_for(platform))
        .join("Default");
    let encrypted = match platform {
        Platform::MacOS => encrypt_for_tests(b"v10", SAFE_STORAGE.as_bytes(), 1003, PASSWORD),
        _ => encrypt_for_tests(b"v10", b"peanuts", 1, PASSWORD),
    };
    write_login_data_for_tests(
        &profile,
        &[(
            "http://login.example.test:8000/",
            "ada@example.test",
            encrypted,
        )],
    )
    .unwrap();
    let host = Arc::new(FakeHost::new().with_home(home.path()).with_responder(|c| {
        assert!(
            c.args.iter().any(|a| a == MAC_SAFE_STORAGE),
            "only the Safe Storage item is read: {c:?}"
        );
        if c.args.iter().any(|a| a == "-w") {
            Ok(HostOutput::ok(format!("{SAFE_STORAGE}\n").into_bytes()))
        } else {
            Ok(HostOutput::ok(b"    \"acct\"<blob>=\"Chrome\"\n".to_vec()))
        }
    }));
    (home, host)
}

struct Rig {
    _reg: tempfile::TempDir,
    _vault: tempfile::TempDir,
    _home: tempfile::TempDir,
    mock: Arc<MockServer>,
    keypair: Arc<MachineKeypair>,
    spaces: Spaces,
    kv: Keyvault,
    mcp: McpServer,
    cua: CallerIdentity,
    space: String,
}

async fn rig() -> Rig {
    rig_with(None).await
}

/// [`rig`], routed through a relay path prefix when `relay_prefix` names one
/// (relay emulation; see `MockAuth::prefix`), so the Space's
/// [`cua_spacesd_client::EndpointKind`] is `Relay` instead of `Direct`.
async fn rig_with(relay_prefix: Option<&str>) -> Rig {
    let auth = MockAuth {
        token: Some("t".into()),
        prefix: relay_prefix.map(str::to_owned),
        ..Default::default()
    };
    rig_for(auth, None).await
}

/// A Space added by address, or the only machine `relay` lists.
async fn rig_for(auth: MockAuth, relay: Option<cua_spaces::RelayAccount>) -> Rig {
    let relay_prefix = auth.prefix.clone();
    let mock = Arc::new(MockServer::start(auth).await);
    // The tool needs the Space's cua-driver registry.
    mock.state.advertise(&["driver", "driver.sealed_call"]);
    let keypair = Arc::new(MachineKeypair::generate());
    let guest = guest_id(keypair.public(), OS_IDENTITY);
    mock.state
        .set_machine_seal_public_key(keypair.public().to_bytes());
    mock.state.set_machine_seal_guest_id(&guest);
    let reg = tempfile::tempdir().unwrap();
    let builder = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .probe_timeout(Duration::from_secs(20));
    let (spaces, space) = match relay {
        Some(relay) => {
            let spaces = builder.relay(relay).build();
            let machine = spaces.relay_machines().await.unwrap().remove(0);
            (spaces, format!("relay:{}", machine.id))
        }
        None => {
            let spaces = builder.build();
            let url = format!("{}{}", mock.url(), relay_prefix.unwrap_or_default());
            let info = spaces
                .add(&url, Some("t".into()), Some("work".into()))
                .await
                .unwrap();
            (spaces, info.id)
        }
    };
    let (home, host) = synthetic_chrome();
    let backend = Arc::new(
        DaemonBackend::new(spaces.clone(), Arc::new(AppSessions::builtin())).with_host(host),
    );
    let vault = tempfile::tempdir().unwrap();
    let kv = Keyvault::new(
        vault.path().join("keyvault"),
        backend,
        Arc::new(FakePresence::new(true)),
        false,
    )
    .unwrap();
    spaces.set_site_login_broker(Some(kv.site_login_broker()));
    spaces.set_space_retirement(Some(kv.retirement()));
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    kv.broker()
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("correct horse battery".into()),
                recovery_key: false,
            },
        )
        .await
        .unwrap();
    Rig {
        _reg: reg,
        _vault: vault,
        _home: home,
        mock,
        keypair,
        spaces: spaces.clone(),
        kv,
        mcp: McpServer::new(spaces),
        cua,
        space,
    }
}

async fn call(r: &Rig, args: Value) -> (bool, Value) {
    let out = r.mcp.call("request_site_login", args).await;
    let v = out.to_result();
    let text = v.to_string();
    assert!(!text.contains(PASSWORD), "the password leaked: {text}");
    (out.is_error, v)
}

/// The structured error, or the JSON of the text content.
fn structured(v: &Value) -> Value {
    if let Some(s) = v.get("structuredContent") {
        return s.clone();
    }
    v["content"][0]["text"]
        .as_str()
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn import_decrypts_the_synthetic_profile_into_one_sealed_item() {
    let r = rig().await;
    let items =
        r.kv.broker()
            .import_passwords(
                &r.cua,
                PasswordImportSpec {
                    app: "chrome".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    assert_eq!(items.saved, 1);
    r.kv.broker().browse(&r.cua).await.unwrap();
    let held = r.kv.broker().list_items(&r.cua, 0, 10).await.unwrap().items;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, cua_keyvault::ItemKind::Password);
    assert_eq!(
        held[0].domain.as_deref(),
        Some("http://login.example.test:8000")
    );
    let shown = serde_json::to_string(&held).unwrap();
    assert!(!shown.contains(PASSWORD));
}

#[tokio::test]
async fn the_tool_asks_first_refuses_on_deny_and_types_only_after_approval() {
    let r = rig().await;
    let broker = r.kv.broker();
    broker
        .import_passwords(
            &r.cua,
            PasswordImportSpec {
                app: "chrome".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let url = "http://login.example.test:8000/";
    // First call: a request, nothing typed.
    let (err, v) = call(&r, json!({"space": r.space, "url": url, "agent": "ada"})).await;
    assert!(!err, "{v}");
    let s = structured(&v);
    assert_eq!(s["status"], "pending", "{v}");
    let id = s["request_id"].as_str().unwrap().to_string();
    let pending = broker.list_pending(&r.cua).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request.agent.as_deref(), Some("ada"));
    // Still undecided.
    let (_, v) = call(
        &r,
        json!({"space": r.space, "url": url, "request_id": id, "wait_secs": 1}),
    )
    .await;
    assert_eq!(structured(&v)["status"], "pending", "{v}");
    // The user declines: refused, typed nothing.
    broker.deny(&r.cua, &id).await.unwrap();
    let (err, v) = call(
        &r,
        json!({"space": r.space, "url": url, "request_id": id, "wait_secs": 1}),
    )
    .await;
    assert!(err, "{v}");
    assert_eq!(structured(&v)["error"]["kind"], "login_refused", "{v}");
    // A new request, approved: the Keyvault reaches the Space's cua-driver
    // (the mock serves none, so the fill itself fails there, audited).
    let (_, v) = call(&r, json!({"space": r.space, "url": url, "agent": "ada"})).await;
    let id = structured(&v)["request_id"].as_str().unwrap().to_string();
    broker
        .approve(&r.cua, &id, Default::default())
        .await
        .unwrap();
    let (err, v) = call(
        &r,
        json!({"space": r.space, "url": url, "request_id": id, "wait_secs": 2}),
    )
    .await;
    assert!(err, "{v}");
    assert!(v.to_string().contains("browser_prepare"), "{v}");
    let audit = broker.audit_tail(&r.cua, 100).await.unwrap();
    let kinds: Vec<(&str, &str)> = audit
        .iter()
        .map(|e| (e.event.kind.as_str(), e.event.decision.as_str()))
        .collect();
    for want in [
        ("login.request", "pending"),
        ("login.denied", "deny"),
        ("login.authorize", "allow"),
        ("login.fill", "error"),
    ] {
        assert!(kinds.contains(&want), "{want:?} in {kinds:?}");
    }
    let audit_text = serde_json::to_string(&audit).unwrap();
    assert!(!audit_text.contains(PASSWORD));
}

#[tokio::test]
async fn without_a_keyvault_the_tool_is_fail_closed() {
    let r = rig().await;
    if let Some(s) = r.mcp.spaces() {
        s.set_site_login_broker(None);
    }
    let (err, v) = call(
        &r,
        json!({"space": r.space, "url": "http://login.example.test:8000/"}),
    )
    .await;
    assert!(err, "{v}");
    assert_eq!(
        structured(&v)["error"]["kind"],
        "host_capability_missing",
        "{v}"
    );
}

/// Every driver call the Space got, as the bytes on the connection.
type Calls = Arc<Mutex<Vec<MockDriverCall>>>;

impl Rig {
    /// Gives the Space a browser on the sign-in page whose cua-driver opens
    /// sealed calls with `self.keypair`.
    fn browser(&self) -> Calls {
        self.browser_answering(json!({"result": {"value": "submitted"}}))
    }

    /// [`Self::browser`], whose page answers the login with `answer`.
    fn browser_answering(&self, answer: Value) -> Calls {
        let calls = Calls::default();
        let (seen, keypair) = (calls.clone(), self.keypair.clone());
        let replay = ReplayGuard::new();
        self.mock.state.set_driver(Arc::new(move |call| {
            seen.lock().unwrap().push(call.clone());
            let mut reply = None;
            let args: Value = match call {
                MockDriverCall::Tool(_, args) => serde_json::from_str(&args).unwrap(),
                MockDriverCall::Sealed(wire) => {
                    let envelope = SealedEnvelope::from_bytes(&wire).unwrap();
                    let (call, key) = cua_machine_seal::open_for_reply(
                        &keypair,
                        &guest_id(keypair.public(), OS_IDENTITY),
                        purpose::KEYVAULT_SITE_LOGIN,
                        &replay,
                        &envelope,
                    )
                    .map_err(|e| tonic::Status::invalid_argument(e.to_string()))?;
                    reply = Some(key);
                    let mut call: Value = serde_json::from_slice(&call).unwrap();
                    let values = &call["arguments"]["params"]["arguments"];
                    assert_eq!(values[1]["value"], USER);
                    assert_eq!(values[2]["value"], PASSWORD);
                    call["arguments"].take()
                }
            };
            let result = match args["method"].as_str().unwrap() {
                "Page.getFrameTree" => {
                    json!({"frameTree": {"frame": {"url": URL, "securityOrigin": ORIGIN}}})
                }
                "Runtime.evaluate" => json!({"result": {"subtype": "node", "objectId": "field"}}),
                "Runtime.callFunctionOn" => answer.clone(),
                _ => json!({}),
            };
            let result = json!({"status": "ok", "result": result});
            Ok(match reply {
                None => result.to_string().into_bytes(),
                Some(key) => key
                    .seal(
                        json!({"is_error": false, "structured": result})
                            .to_string()
                            .as_bytes(),
                    )
                    .unwrap(),
            })
        }));
        calls
    }

    /// Imports the saved login, asks to sign in and approves it. Returns the
    /// retry's arguments.
    async fn approved(&self) -> Value {
        self.kv
            .broker()
            .import_passwords(
                &self.cua,
                PasswordImportSpec {
                    app: "chrome".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        self.approve_again().await
    }

    async fn approve_again(&self) -> Value {
        let (err, v) = call(self, json!({"space": self.space, "url": URL})).await;
        assert!(!err, "{v}");
        let id = structured(&v)["request_id"].as_str().unwrap().to_string();
        self.kv
            .broker()
            .approve(&self.cua, &id, Default::default())
            .await
            .unwrap();
        json!({
            "space": self.space, "url": URL, "request_id": id, "wait_secs": 2,
            "session": "s", "target_id": "bt-1", "tab_id": "tab-1",
        })
    }

    async fn audit(&self) -> String {
        let audit = self.kv.broker().audit_tail(&self.cua, 100).await.unwrap();
        let text = serde_json::to_string(&audit).unwrap();
        assert!(!text.contains(PASSWORD));
        text
    }
}

/// Direct and relayed connections alike: the login crosses once, sealed to
/// the Space's key and guest id, and nothing else on the connection, in
/// the answer or in the audit log holds it.
#[tokio::test]
async fn the_login_crosses_every_route_only_sealed_to_the_space() {
    for route in [None, Some("/m/fake-machine")] {
        let r = rig_with(route).await;
        let calls = r.browser();
        let args = r.approved().await;
        let (err, v) = call(&r, args).await;
        assert!(!err, "{v}");
        assert_eq!(structured(&v)["status"], "filled", "{v}");
        assert!(!v.to_string().contains(USER), "{v}");
        let mut sealed = vec![];
        for call in calls.lock().unwrap().iter() {
            match call {
                MockDriverCall::Tool(_, args) => {
                    assert!(!args.contains(PASSWORD) && !args.contains(USER), "{args}");
                    assert!(!args.contains("callFunctionOn"), "{args}");
                }
                MockDriverCall::Sealed(wire) => {
                    let text = String::from_utf8_lossy(wire);
                    assert!(!text.contains(PASSWORD) && !text.contains(USER));
                    sealed.push(SealedEnvelope::from_bytes(wire).unwrap());
                }
            }
        }
        assert_eq!(sealed.len(), 1);
        assert_eq!(
            sealed[0].space_id(),
            guest_id(r.keypair.public(), OS_IDENTITY)
        );
        assert_eq!(sealed[0].purpose(), purpose::KEYVAULT_SITE_LOGIN);
        assert!(!r.audit().await.contains(USER));
    }
}

/// A Space with no key, or one from before sealed calls, gets nothing: not a
/// single driver call, on a direct connection either.
#[tokio::test]
async fn a_space_that_cannot_open_a_sealed_login_is_refused() {
    for route in [None, Some("/m/fake-machine")] {
        for no_key in [true, false] {
            let r = rig_with(route).await;
            let calls = r.browser();
            if no_key {
                r.mock.state.clear_machine_seal_public_key();
            } else {
                r.mock.state.unadvertise(&["driver.sealed_call"]);
            }
            let args = r.approved().await;
            let (err, v) = call(&r, args).await;
            assert!(err, "{v}");
            assert!(v.to_string().contains("never sent unsealed"), "{v}");
            assert!(calls.lock().unwrap().is_empty());
            assert!(r.audit().await.contains("login.fill"));
        }
    }
}

/// A page can throw the password back. The tool's answer and the audit log
/// say only that the sign-in failed.
#[tokio::test]
async fn a_page_error_that_quotes_the_password_goes_nowhere() {
    let r = rig_with(Some("/m/fake-machine")).await;
    let calls = r.browser_answering(json!({
        "result": {"type": "object"},
        "exceptionDetails": {"text": format!("Uncaught {PASSWORD} for {USER}")},
    }));
    let args = r.approved().await;
    let (err, v) = call(&r, args).await;
    assert!(err, "{v}");
    assert!(!v.to_string().contains(USER), "{v}");
    assert!(!r.audit().await.contains(USER));
    let sealed = |c: &&MockDriverCall| matches!(c, MockDriverCall::Sealed(_));
    assert_eq!(calls.lock().unwrap().iter().filter(sealed).count(), 1);
}

impl Rig {
    /// Another guest answers at the Space's address from now on.
    fn replace_guest(&self, keypair: &MachineKeypair, os_identity: &str) {
        let state = &self.mock.state;
        state.set_machine_seal_public_key(keypair.public().to_bytes());
        state.set_machine_seal_guest_id(&guest_id(keypair.public(), os_identity));
    }

    /// Asks again and expects the changed key to be noticed.
    async fn refused_for_its_key(&self, calls: &Calls) {
        calls.lock().unwrap().clear();
        let args = self.approve_again().await;
        let (err, v) = call(self, args).await;
        assert!(err, "{v}");
        assert!(v.to_string().contains("sealing key changed"), "{v}");
        assert!(calls.lock().unwrap().is_empty());
    }
}

/// The key a Space had at its first sign-in is the only one sealed to, and
/// only as held by the same guest.
#[tokio::test]
async fn a_space_whose_key_or_guest_changed_is_refused() {
    let r = rig_with(Some("/m/fake-machine")).await;
    let calls = r.browser();
    let args = r.approved().await;
    assert!(!call(&r, args).await.0);
    r.replace_guest(&MachineKeypair::generate(), OS_IDENTITY);
    r.refused_for_its_key(&calls).await;
    r.replace_guest(&r.keypair, "a clone of the first one");
    r.refused_for_its_key(&calls).await;
    // The first one again.
    r.replace_guest(&r.keypair, OS_IDENTITY);
    let args = r.approve_again().await;
    assert!(!call(&r, args).await.0);
}

/// A key everyone knows the secret of is not one, pinned or not.
#[tokio::test]
async fn a_space_with_a_low_order_key_is_refused() {
    let r = rig_with(Some("/m/fake-machine")).await;
    let calls = r.browser();
    r.mock.state.set_machine_seal_public_key([0; 32]);
    let args = r.approved().await;
    let (err, v) = call(&r, args).await;
    assert!(err, "{v}");
    assert!(v.to_string().contains("low order"), "{v}");
    assert!(calls.lock().unwrap().is_empty());
    assert!(!r.spaces.home_dir().join("site-login-seal-pins").exists());
}

/// The relay's own list of machines decides nothing about a pinned key: a
/// relay that drops a Space and lists it again, with a key of its own, is
/// refused until the user removes the Space here.
#[tokio::test]
async fn a_relay_cannot_reset_the_pinned_key_by_unlisting_the_space() {
    const MACHINE: &str = "0123abcd4567ef89";
    let relay = cua_host::testing::FakeRelay::start().await;
    relay.add_account("tok", "ada", None);
    let client = cua_host::RelayClient::new(&relay.url).unwrap();
    let list = async || {
        let machine = cua_host::relay::RegisterRequest {
            id: MACHINE.into(),
            name: "studio".into(),
            allow: vec![],
            host: None,
            meta: Default::default(),
        };
        client.register("tok", &machine).await.unwrap();
        relay.set_online(MACHINE, true, "1.0.0");
    };
    list().await;
    let account = cua_spaces::RelayAccount::new(
        &relay.url,
        Arc::new(cua_spaces::relay::StaticToken("tok".into())),
    );
    let r = rig_for(MockAuth::default(), Some(account)).await;
    relay.tunnel(MACHINE, &r.mock.url());
    let id = cua_spaces::SpaceId::parse(&r.space).unwrap();
    assert_eq!(r.space, format!("relay:{MACHINE}"));
    let calls = r.browser();
    let args = r.approved().await;
    let (err, v) = call(&r, args).await;
    assert!(!err, "{v}");
    let first = r.spaces.instance_id(&id).unwrap();

    // Unlisted: the Space ends here, with its grants.
    client.delete_machine("tok", MACHINE, false).await.unwrap();
    r.spaces.relay_machines().await.unwrap();
    assert!(r.spaces.instance_id(&id).is_err());
    // Listed again, as another Space, by a relay that swapped the key.
    list().await;
    r.replace_guest(&MachineKeypair::generate(), "the relay's own machine");
    r.spaces.relay_machines().await.unwrap();
    assert_ne!(r.spaces.instance_id(&id).unwrap(), first);
    r.refused_for_its_key(&calls).await;
    // Adding it again without removing it changes nothing either.
    r.spaces.add(&r.space, None, None).await.unwrap();
    r.refused_for_its_key(&calls).await;

    // The user removes it: what is added next is trusted anew. With its last
    // pin gone the store has no file, as an empty one is refused.
    let pins = r.spaces.home_dir().join("site-login-seal-pins");
    assert!(pins.exists());
    r.spaces.remove(&r.space).await.unwrap();
    assert!(!pins.exists());
}

/// Pins that cannot be read could hide a changed key, so nothing is sent.
#[tokio::test]
async fn an_unreadable_pin_store_is_refused() {
    let r = rig().await;
    let calls = r.browser();
    std::fs::write(r.spaces.home_dir().join("site-login-seal-pins"), "garbage").unwrap();
    let args = r.approved().await;
    let (err, v) = call(&r, args).await;
    assert!(err, "{v}");
    assert!(calls.lock().unwrap().is_empty());
}

/// The caller cannot ask for an unsealed sign-in: not when filing the
/// request, and not on the retry of one the user approved.
#[tokio::test]
async fn a_caller_that_asks_for_plaintext_is_refused() {
    let r = rig_with(Some("/m/fake-machine")).await;
    let calls = r.browser();
    r.mock.state.unadvertise(&["driver.sealed_call"]);
    for ack in [json!(true), json!("true"), json!(1)] {
        let (err, v) = call(
            &r,
            json!({"space": r.space, "url": URL, "relay_plaintext_ack": ack}),
        )
        .await;
        assert!(err, "{v}");
        assert!(
            v.to_string()
                .contains("relay_plaintext_ack is not supported"),
            "{v}"
        );
    }
    let pending = r.kv.broker().list_pending(&r.cua).await.unwrap();
    assert!(pending.is_empty());

    let mut args = r.approved().await;
    args["relay_plaintext_ack"] = json!(true);
    let (err, v) = call(&r, args.clone()).await;
    assert!(err, "{v}");
    assert!(
        v.to_string()
            .contains("relay_plaintext_ack is not supported"),
        "{v}"
    );
    // The old default asks for nothing, and changes nothing.
    args["relay_plaintext_ack"] = json!(false);
    let (err, v) = call(&r, args).await;
    assert!(err, "{v}");
    assert!(v.to_string().contains("never sent unsealed"), "{v}");
    assert!(calls.lock().unwrap().is_empty());
}
