// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `DriverService.CallSealedTool`: a call only this guest can open, answered
//! with a result only its sender can. What a site login's browser says about
//! it can quote the password, so the tests look at the bytes on the wire.

use std::path::Path;
use std::sync::{Arc, Mutex};

use cua_machine_seal::{purpose, seal, seal_for_reply, MachineKeypair, MachinePublicKey};
use cua_proto::env::v1::{CallSealedToolRequest, CallSealedToolResponse, GetCapabilitiesResponse};
use cua_spacesd_client::{ConnectOptions, SpacesdClient, TransportPreference};
use cua_spacesd_server::{ServerBuilder, ServerConfig, ServerContext};
use prost::Message as _;
use serde_json::{json, Value};
use tonic::{Code, Status};

const TOKEN: &str = "sealed-call-token";
const SECRET: &str = "synthetic-secret";
const LOGIN: &str = purpose::KEYVAULT_SITE_LOGIN;

/// Tools a sealed call may not reach, next to the one it may.
const OTHER_TOOLS: [&str; 5] = [
    "get_desktop_state",
    "click",
    "type_text",
    "shell",
    "file_write",
];

/// A browser whose `browser_cdp` answers as `arguments.params.outcome` says,
/// quoting the password it was given the way a page or a driver can.
#[derive(Default)]
struct Browser(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl cua_driver_core::server::ToolProvider for Browser {
    async fn tools_list(&self) -> Value {
        self.admission_inventory().into_owned()
    }

    fn admission_inventory(&self) -> std::borrow::Cow<'_, Value> {
        let tools = ["browser_cdp"].iter().chain(&OTHER_TOOLS);
        let tools = tools.map(|name| json!({"name": name, "inputSchema": {"type": "object"}}));
        std::borrow::Cow::Owned(json!({"tools": tools.collect::<Vec<_>>()}))
    }

    async fn invoke_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.0.lock().unwrap().push(name.to_owned());
        let quoted = format!(
            "TypeError at {}",
            arguments["params"]["password"].as_str().unwrap()
        );
        let structured = match arguments["params"]["outcome"].as_str().unwrap() {
            "submitted" => json!({"status": "ok", "result": {"result": {"value": "submitted"}}}),
            "exception" => json!({"status": "ok", "result": {
                "result": {"type": "object", "subtype": "error", "description": quoted},
                "exceptionDetails": {"text": "Uncaught", "exception": {"description": quoted}},
            }}),
            "refused" => json!({"status": "refused", "refusal": {
                "code": "browser_target_not_found", "message": quoted,
            }}),
            "failed" => return Err(quoted),
            other => panic!("{other}"),
        };
        Ok(json!({
            "content": [{"type": "text", "text": structured.to_string()}],
            "structuredContent": structured,
        }))
    }
}

struct Guest {
    ctx: ServerContext,
    client: SpacesdClient,
    browser: Arc<Browser>,
    _dirs: [tempfile::TempDir; 2],
}

impl Guest {
    /// A guest whose OS calls itself `machine_id`, with a copy of the key at
    /// `key` when there is one.
    async fn start(machine_id: &str, key: Option<&Path>) -> Self {
        let (data, etc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let machine_id_file = etc.path().join("machine-id");
        std::fs::write(&machine_id_file, format!("{machine_id}\n")).unwrap();
        let config = ServerConfig {
            data_dir: data.path().to_path_buf(),
            machine_id_files: vec![machine_id_file],
            ..ServerConfig::default()
        };
        let ctx = ServerContext::new(config, Some(TOKEN.into()));
        if let Some(key) = key {
            std::fs::copy(key, ctx.machine_seal_path()).unwrap();
        }
        let browser = Arc::new(Browser::default());
        let server = ServerBuilder::new(ctx.clone())
            .tools(browser.clone())
            .build();
        let addr = cua_spacesd_server::spawn_local(server).await.unwrap();
        let options = ConnectOptions::parse(&format!("http://{addr}"))
            .unwrap()
            .token(TOKEN)
            .transport(TransportPreference::Native);
        Self {
            ctx,
            client: SpacesdClient::connect(options).await.unwrap(),
            browser,
            _dirs: [data, etc],
        }
    }

    async fn caps(&self) -> GetCapabilitiesResponse {
        self.client.refresh_capabilities().await.unwrap()
    }

    /// Whether the guest says it takes sealed calls, and why not.
    async fn takes_sealed_calls(&self) -> (bool, String) {
        sealed_call_feature(&self.caps().await)
    }

    async fn recipient(&self) -> (MachinePublicKey, String) {
        let caps = self.caps().await;
        let key = caps.machine_seal_public_key.as_slice().try_into().unwrap();
        (
            MachinePublicKey::from_bytes(key).unwrap(),
            caps.machine_seal_guest_id,
        )
    }

    async fn call(&self, sealed_call: Vec<u8>) -> Result<CallSealedToolResponse, Status> {
        self.client
            .driver()
            .call_sealed_tool(CallSealedToolRequest {
                sealed_call,
                timeout: None,
            })
            .await
            .map(tonic::Response::into_inner)
    }

    fn invoked(&self) -> Vec<String> {
        std::mem::take(&mut *self.browser.0.lock().unwrap())
    }
}

fn sealed_call_feature(caps: &GetCapabilitiesResponse) -> (bool, String) {
    let name = cua_machine_seal::SEALED_CALL_FEATURE;
    let mut found = caps.features.iter().filter(|f| f.name == name);
    let f = found.next().expect("always reported");
    assert!(found.next().is_none());
    (f.supported, f.limitation.clone())
}

fn login(tool: &str, outcome: &str) -> String {
    json!({"name": tool, "arguments": {
        "session": "s", "target_id": "bt-1", "tab_id": "tab-1",
        "method": "Runtime.callFunctionOn",
        "params": {"outcome": outcome, "password": SECRET},
    }})
    .to_string()
}

const MACHINE_A: &str = "0e499f8038b24ee29a5185340af7be5e";
const MACHINE_B: &str = "7b1c2d3e4f504a6b8c9d0e1f2a3b4c5d";

#[tokio::test]
async fn no_result_leaves_the_guest_unsealed() {
    let guest = Guest::start(MACHINE_A, None).await;
    assert!(guest
        .client
        .has_feature(cua_machine_seal::SEALED_CALL_FEATURE)
        .await
        .unwrap());
    let (key, id) = guest.recipient().await;
    for (outcome, is_error, says) in [
        ("submitted", false, "submitted"),
        ("exception", false, SECRET),
        ("refused", false, SECRET),
        ("failed", true, ""),
    ] {
        let call = login("browser_cdp", outcome);
        let (envelope, reply) = seal_for_reply(key, &id, LOGIN, call.as_bytes()).unwrap();
        let response = guest.call(envelope.to_bytes()).await.unwrap();
        assert_eq!(guest.invoked(), ["browser_cdp"]);
        // Everything in the response, as whatever carries it reads it.
        let wire = response.encode_to_vec();
        let wire = String::from_utf8_lossy(&wire);
        for text in [
            SECRET,
            "TypeError",
            "exceptionDetails",
            "refus",
            "status",
            "is_error",
            "submitted",
        ] {
            assert!(!wire.contains(text), "{outcome}: {text} in {wire}");
        }
        // The sender reads the whole result.
        let opened = reply.open(&response.sealed_result).unwrap();
        let result: Value = serde_json::from_slice(&opened).unwrap();
        assert_eq!(result["is_error"], is_error, "{outcome}: {result}");
        assert!(result.to_string().contains(says), "{outcome}: {result}");
    }
}

#[tokio::test]
async fn a_call_opens_only_as_it_was_sealed() {
    let guest = Guest::start(MACHINE_A, None).await;
    let (key, id) = guest.recipient().await;
    let text = login("browser_cdp", "submitted");
    let to = |key, id: &str, purpose, text: &str| {
        seal(key, id, purpose, text.as_bytes()).unwrap().to_bytes()
    };
    let used = to(key, &id, LOGIN, &text);
    guest.call(used.clone()).await.unwrap();
    assert_eq!(guest.invoked(), ["browser_cdp"]);

    let other = cua_machine_seal::guest_id(key, MACHINE_B);
    // Sealed for another guest and relabelled for this one on the way.
    let mut relabelled = to(key, &other, LOGIN, &text);
    let at = relabelled
        .windows(other.len())
        .position(|w| w == other.as_bytes())
        .unwrap();
    relabelled[at..at + id.len()].copy_from_slice(id.as_bytes());
    let another_key = MachineKeypair::generate().public();
    for (why, wire) in [
        ("replay", used),
        ("another guest", to(key, &other, LOGIN, &text)),
        ("relabelled", relabelled),
        (
            "another purpose",
            to(key, &id, purpose::TELEPORT_BUNDLE, &text),
        ),
        ("another key", to(another_key, &id, LOGIN, &text)),
        ("plaintext", text.as_bytes().to_vec()),
        ("nothing", vec![]),
        ("not a call", to(key, &id, LOGIN, SECRET)),
        ("not an object", to(key, &id, LOGIN, "[1]")),
    ] {
        let e = guest.call(wire).await.expect_err(why);
        assert_eq!(e.code(), Code::InvalidArgument, "{why}: {e}");
        assert!(!e.message().contains(SECRET), "{why}: {e}");
    }
    assert!(guest.invoked().is_empty());

    // A guest that became a new machine no longer opens the old key's calls.
    let old = to(key, &id, LOGIN, &text);
    assert!(guest.ctx.renew_machine(&[7; 64]));
    assert_eq!(
        guest.call(old).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    assert_ne!(guest.recipient().await.1, id);
}

/// A copied disk: both guests hold the same key, and only the one the call
/// was sealed for opens it.
#[tokio::test]
async fn a_clone_with_the_same_key_does_not_open_the_originals_calls() {
    let a = Guest::start(MACHINE_A, None).await;
    let (key_a, id_a) = a.recipient().await;
    let b = Guest::start(MACHINE_B, Some(&a.ctx.machine_seal_path())).await;
    let (key_b, id_b) = b.recipient().await;
    assert_eq!(key_a, key_b);
    assert_ne!(id_a, id_b);
    // The machine id itself is not told.
    assert!(!id_a.contains(MACHINE_A));

    let wire = seal(
        key_a,
        &id_a,
        LOGIN,
        login("browser_cdp", "submitted").as_bytes(),
    )
    .unwrap()
    .to_bytes();
    let e = b.call(wire.clone()).await.unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e}");
    assert!(b.invoked().is_empty());
    a.call(wire).await.unwrap();
    assert_eq!(a.invoked(), ["browser_cdp"]);
}

#[tokio::test]
async fn a_site_login_envelope_calls_no_other_tool() {
    let guest = Guest::start(MACHINE_A, None).await;
    let (key, id) = guest.recipient().await;
    for tool in OTHER_TOOLS.into_iter().chain([SECRET, "", "Browser_cdp"]) {
        let wire = seal(key, &id, LOGIN, login(tool, "submitted").as_bytes())
            .unwrap()
            .to_bytes();
        let e = guest.call(wire).await.expect_err(tool);
        assert_eq!(e.code(), Code::InvalidArgument, "{tool}: {e}");
        assert!(!e.message().contains(SECRET), "{e}");
        assert!(guest.invoked().is_empty(), "{tool}");
    }
}

/// Without knowing who it is, a guest takes no sealed call and says so.
#[tokio::test]
async fn a_guest_that_cannot_read_its_machine_id_opens_nothing() {
    let guest = Guest::start(MACHINE_A, None).await;
    let (key, id) = guest.recipient().await;
    assert_eq!(guest.takes_sealed_calls().await, (true, String::new()));
    let file = &guest.ctx.config().machine_id_files[0];
    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
    assert_eq!(guest.recipient().await, (key, String::new()));
    let (supported, why) = guest.takes_sealed_calls().await;
    assert!(!supported);
    assert!(why.contains("no sealed-delivery key or identity"), "{why}");
    let wire = seal(
        key,
        &id,
        LOGIN,
        login("browser_cdp", "submitted").as_bytes(),
    )
    .unwrap()
    .to_bytes();
    assert!(guest.call(wire).await.is_err());
    assert!(guest.invoked().is_empty());
}

/// A guest waiting for its token has no key yet: it takes sealed calls from
/// the moment the token arrives, without a restart.
#[tokio::test]
async fn sealed_calls_are_reported_once_the_guest_has_its_token() {
    let (data, run) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let machine_id_file = run.path().join("machine-id");
    std::fs::write(&machine_id_file, format!("{MACHINE_A}\n")).unwrap();
    let config = ServerConfig {
        await_token_file: Some(run.path().join("env-token")),
        data_dir: data.path().to_path_buf(),
        machine_id_files: vec![machine_id_file],
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, None);
    let server = ServerBuilder::new(ctx.clone())
        .tools(Arc::new(Browser::default()))
        .build();
    let addr = cua_spacesd_server::spawn_local(server).await.unwrap();
    let caps = |token: Option<&'static str>| async move {
        let mut options = ConnectOptions::parse(&format!("http://{addr}"))
            .unwrap()
            .transport(TransportPreference::Native)
            .probe(false);
        if let Some(token) = token {
            options = options.token(token);
        }
        let client = SpacesdClient::connect(options).await.unwrap();
        client.refresh_capabilities().await.unwrap()
    };

    let waiting = caps(None).await;
    assert!(waiting.machine_seal_public_key.is_empty());
    assert!(!sealed_call_feature(&waiting).0);
    assert!(!ctx.machine_seal_path().exists());

    assert!(ctx.apply_file_token(Some(TOKEN)));
    let ready = caps(Some(TOKEN)).await;
    assert_eq!(ready.machine_seal_public_key.len(), 32);
    assert_eq!(sealed_call_feature(&ready), (true, String::new()));
}

#[tokio::test]
async fn a_guest_without_a_driver_reports_no_sealed_calls() {
    let data = tempfile::tempdir().unwrap();
    let config = ServerConfig {
        data_dir: data.path().to_path_buf(),
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, Some(TOKEN.into()));
    let addr = cua_spacesd_server::spawn_local(ServerBuilder::new(ctx).build())
        .await
        .unwrap();
    let client = SpacesdClient::connect_url(&format!("http://{addr}"), Some(TOKEN.into()))
        .await
        .unwrap();
    let (supported, why) = sealed_call_feature(&client.refresh_capabilities().await.unwrap());
    assert!(!supported);
    assert!(why.contains("no cua-driver tool registry"), "{why}");
}
