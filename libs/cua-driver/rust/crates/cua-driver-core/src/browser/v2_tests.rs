// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The three browser tools against a scripted Chromium and a scripted
//! operating system.

use super::engine::BrowserEngine;
use super::mock_cdp::{MockCdpServer, MockEvent, MockReply};
use super::platform::{BrowserChild, BrowserPlatform};
use super::refusal::BrowserRefusal;
use super::tools::{BrowserCdpTool, BrowserPrepareTool, GetBrowserStateTool};
use super::types::*;
use crate::consent::{ConsentAction, ConsentRequest, ProtectedConsentProvider, ProviderDecision};
use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const PID: i64 = 41;
const AT: Rect = Rect {
    x: 10.0,
    y: 20.0,
    width: 800.0,
    height: 600.0,
};

/// One page of the scripted browser: target id, title, and the id and bounds
/// of its window. Without a window the page is a side panel.
type MockPage = (&'static str, &'static str, Option<(i64, Rect)>);

struct Browser {
    pages: Vec<MockPage>,
    /// Optional `document.visibilityState === 'visible'` answers keyed by target id.
    visible: std::collections::HashMap<&'static str, bool>,
    /// Like Electron, answers no window queries.
    embedded: bool,
    url: String,
    pdf: bool,
    dialog: bool,
    pid: i64,
    calls: Vec<(String, Option<String>, Value)>,
}

fn answer(browser: &Mutex<Browser>, method: &str, session: Option<&str>, p: &Value) -> MockReply {
    let mut b = browser.lock().unwrap();
    b.calls
        .push((method.into(), session.map(Into::into), p.clone()));
    let event = |method: &str, params: Value| MockEvent {
        method: method.into(),
        params,
        session_id: session.map(Into::into),
    };
    match method {
        "Target.getTargets" => {
            let info = |page: &MockPage| {
                json!({"targetId":page.0, "type":"page", "title":page.1,
                    "url":format!("https://{}.test/", page.0)})
            };
            let pages: Vec<_> = b.pages.iter().map(info).collect();
            MockReply::ok(json!({"targetInfos":pages}))
        }
        "Browser.getWindowForTarget" if b.embedded => MockReply::method_not_found(method),
        "Browser.getWindowForTarget" => {
            let page = b.pages.iter().find(|page| p["targetId"] == page.0).unwrap();
            match page.2 {
                None => MockReply::err(-32000, "Browser window not found"),
                Some((id, at)) => MockReply::ok(json!({"windowId":id, "bounds":{
                    "left":at.x, "top":at.y, "width":at.width, "height":at.height}})),
            }
        }
        "Target.attachToTarget" => {
            let session = format!("s-{}", p["targetId"].as_str().unwrap());
            MockReply::ok(json!({"sessionId":session}))
        }
        "Page.enable" if b.dialog => MockReply::ok(json!({})).with_events(vec![event(
            "Page.javascriptDialogOpening",
            json!({"type":"confirm", "message":"private"}),
        )]),
        "Page.getFrameTree" if b.dialog => MockReply::hang(),
        "Page.getFrameTree" if b.url.is_empty() => {
            b.url = "https://a.test/first".into();
            MockReply::ok(json!({"frameTree":{"frame":{"url":""}}})).with_events(vec![
                event("Page.frameNavigated", json!({"frame":{"id":"a"}})),
                event("Page.domContentEventFired", json!({})),
            ])
        }
        "Page.getFrameTree" => {
            let mime = if b.pdf {
                "application/pdf"
            } else {
                "text/html"
            };
            MockReply::ok(json!({"frameTree":{"frame":{"url":b.url, "mimeType":mime}}}))
        }
        "Target.getTargetInfo" => MockReply::ok(json!({"targetInfo":{"url":b.url}})),
        "Page.handleJavaScriptDialog" => {
            b.dialog = false;
            MockReply::ok(json!({}))
                .with_events(vec![event("Page.javascriptDialogClosed", json!({}))])
        }
        "Runtime.evaluate" => match p["expression"].as_str().unwrap() {
            "document.visibilityState === 'visible'" => {
                let target = session.and_then(|s| s.strip_prefix("s-"));
                match target.and_then(|id| b.visible.get(id).copied()) {
                    Some(visible) => MockReply::ok(json!({"result":{"value":visible}})),
                    None => MockReply::ok(json!({"result":{"value":"unknown"}})),
                }
            }
            "location.href = '/next'" => {
                MockReply::err(-32000, "Inspected target navigated or closed").with_events(vec![
                    event("Page.frameNavigated", json!({"frame":{"id":"next"}})),
                    event("Page.domContentEventFired", json!({})),
                ])
            }
            "confirm('?')" => {
                b.dialog = true;
                MockReply::hang().with_events(vec![event(
                    "Page.javascriptDialogOpening",
                    json!({"type":"confirm"}),
                )])
            }
            "return 1" => MockReply::ok(json!({"exceptionDetails":{"exception":{
                "description":"SyntaxError: Illegal return statement"}}})),
            expression => MockReply::ok(json!({"result":{"value":expression}})),
        },
        "Accessibility.getFullAXTree" if session == Some("viewer") => {
            MockReply::ok(json!({"nodes":[{"name":{"value":"Page 1"}}]}))
        }
        "Accessibility.getFullAXTree" => {
            MockReply::ok(json!({"nodes":[{"role":{"value":"Iframe"}}]}))
        }
        "Target.setAutoAttach" if p["autoAttach"] == true => {
            let frame = |url: &str| json!({"sessionId":"viewer", "targetInfo":{"type":"iframe", "url":url}});
            let page = event(
                "Target.attachedToTarget",
                json!({"targetInfo":{"type":"page"}}),
            );
            let viewer = frame("chrome-extension://pdf/index.html");
            MockReply::ok(json!({}))
                .with_events(vec![page, event("Target.attachedToTarget", viewer)])
        }
        "SystemInfo.getProcessInfo" => MockReply::ok(json!({"processInfo":[
            {"type":"GPU", "id":7}, {"type":"browser", "id":b.pid}]})),
        "Page.navigate" => {
            b.url = p["url"].as_str().unwrap().into();
            MockReply::ok(json!({"frameId":"f"}))
        }
        "Target.setAutoAttach" | "Target.detachFromTarget" | "Page.enable" | "Input.insertText" => {
            MockReply::ok(json!({}))
        }
        _ => MockReply::method_not_found(method),
    }
}

struct Os {
    identity: &'static str,
    args: Vec<String>,
    windows: Mutex<Vec<NativeWindow>>,
    ports: Vec<u16>,
    profile: tempfile::TempDir,
    url: String,
    /// Shows its remote-debugging prompt in front of other apps.
    prompt_activates: bool,
    input_activates: bool,
    browser: Arc<Mutex<Browser>>,
    running: Arc<AtomicUsize>,
}

/// Stands in for the launched browser until it is dropped.
struct Child(Arc<AtomicUsize>);

impl BrowserChild for Child {
    fn failure(&mut self) -> Option<String> {
        None
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl BrowserPlatform for Os {
    fn executables(&self) -> Vec<PathBuf> {
        vec![std::env::current_exe().unwrap()]
    }

    fn default_profile(&self, _: BrowserProduct) -> Option<PathBuf> {
        Some(self.profile.path().into())
    }

    async fn process(&self, _: i64) -> Result<BrowserProcess, BrowserRefusal> {
        Ok(BrowserProcess {
            classification: BrowserClassification::of(self.identity, false, &self.args),
            args: self.args.clone(),
        })
    }

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal> {
        Ok(ProcessFingerprint {
            pid,
            start_time: Some(1),
            executable: Some("/opt/browser".into()),
        })
    }

    async fn windows(&self, _: i64) -> Result<Vec<NativeWindow>, BrowserRefusal> {
        Ok(self.windows.lock().unwrap().clone())
    }

    async fn listening_ports(&self, _: i64) -> Vec<u16> {
        self.ports.clone()
    }

    fn launch(&self, command: std::process::Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let argument = |name: &str| {
            let args = command.get_args().filter_map(|arg| arg.to_str());
            args.filter_map(|arg| arg.strip_prefix(name))
                .next()
                .map(str::to_owned)
        };
        assert_eq!(argument("--remote-debugging-port").as_deref(), Some("=0"));
        let profile = PathBuf::from(argument("--user-data-dir=").unwrap());
        write_active_port(&profile, &self.url);
        self.browser.lock().unwrap().pid += 1;
        self.running.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Child(self.running.clone())))
    }

    fn input_activates(&self) -> bool {
        self.input_activates
    }

    fn prompt_activates(&self, _: i64) -> bool {
        self.prompt_activates
    }
}

fn write_active_port(profile: &std::path::Path, url: &str) {
    let url = url::Url::parse(url).unwrap();
    let text = format!("{}\n{}", url.port().unwrap(), url.path());
    std::fs::write(profile.join("DevToolsActivePort"), text).unwrap();
}

/// The embedding application that approves use of a person's profile.
#[derive(Default)]
struct Host {
    declines: bool,
    asked: AtomicBool,
}

#[async_trait]
impl ProtectedConsentProvider for Host {
    fn provider_id(&self) -> &'static str {
        "test.host"
    }

    async fn request_consent(&self, request: &ConsentRequest) -> Result<ProviderDecision, String> {
        self.asked.store(true, Ordering::SeqCst);
        Ok(ProviderDecision {
            action: if self.declines {
                ConsentAction::Decline
            } else {
                ConsentAction::Accept
            },
            request_digest: request.request_digest.clone(),
        })
    }
}

struct Fixture {
    engine: Arc<BrowserEngine>,
    browser: Arc<Mutex<Browser>>,
    os: Arc<Os>,
    host: Arc<Host>,
    server: MockCdpServer,
}

async fn fixture(identity: &'static str, set: impl FnOnce(&mut Os, &mut Host)) -> Fixture {
    static ROOT: std::sync::Once = std::sync::Once::new();
    ROOT.call_once(|| {
        let root = std::env::temp_dir().join("cua-browser-test-profiles");
        std::env::set_var("CUA_DRIVER_BROWSER_PROFILE_ROOT", root);
    });
    let browser = Arc::new(Mutex::new(Browser {
        pages: vec![("a", "Alpha", Some((1, AT))), ("b", "Beta", Some((1, AT)))],
        visible: std::collections::HashMap::new(),
        embedded: identity == "electron",
        url: "https://a.test/inbox?token=secret".into(),
        pdf: false,
        dialog: false,
        pid: PID,
        calls: Vec::new(),
    }));
    let served = browser.clone();
    let server = MockCdpServer::start(Arc::new(move |call| {
        answer(
            &served,
            &call.method,
            call.session_id.as_deref(),
            &call.params,
        )
    }))
    .await;
    let mut os = Os {
        identity,
        args: vec![identity.into()],
        windows: Mutex::new(vec![NativeWindow {
            id: 7,
            title: "Beta - Browser".into(),
            bounds: AT,
        }]),
        ports: vec![url::Url::parse(&server.ws_url()).unwrap().port().unwrap()],
        profile: tempfile::tempdir().unwrap(),
        url: server.ws_url(),
        prompt_activates: false,
        input_activates: false,
        browser: browser.clone(),
        running: Arc::default(),
    };
    write_active_port(os.profile.path(), &os.url);
    let mut host = Host::default();
    set(&mut os, &mut host);
    let (os, host) = (Arc::new(os), Arc::new(host));
    Fixture {
        engine: BrowserEngine::new_with_protected_consent_provider(os.clone(), Some(host.clone())),
        browser,
        os,
        host,
        server,
    }
}

fn data(result: &ToolResult) -> Value {
    result.structured_content.clone().unwrap_or_default()
}

fn session(name: &str) -> String {
    format!("{name}-{}", uuid::Uuid::new_v4())
}

impl Fixture {
    async fn prepare(&self, session: &str, extra: Value) -> Value {
        let mut args = json!({"session":session});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        data(
            &BrowserPrepareTool::new(self.engine.clone())
                .invoke(args)
                .await,
        )
    }

    async fn attach(&self, session: &str) -> Value {
        let strategy = json!({"kind":"existing_profile"});
        self.prepare(
            session,
            json!({"pid":PID, "window_id":7, "strategy":strategy}),
        )
        .await
    }

    async fn state(&self, session: &str) -> Value {
        let args = json!({"pid":PID, "window_id":7, "session":session});
        data(
            &GetBrowserStateTool::new(self.engine.clone())
                .invoke(args)
                .await,
        )
    }

    /// Attach, bind, and return a command for the first tab.
    async fn tab(&self, session: &str) -> Value {
        let attached = self.attach(session).await;
        assert_eq!(attached["status"], "ok", "{attached}");
        let state = self.state(session).await;
        json!({"session":session, "target_id":state["target_id"],
            "tab_id":state["tabs"][0]["tab_id"]})
    }

    async fn cdp(&self, tab: &Value, method: &str, params: Value) -> (bool, Value) {
        let mut args = tab.clone();
        args["method"] = json!(method);
        args["params"] = params;
        let result = BrowserCdpTool::new(self.engine.clone()).invoke(args).await;
        (result.is_error != Some(true), data(&result))
    }

    async fn eval(&self, tab: &Value, expression: &str) -> (bool, Value) {
        self.cdp(tab, "Runtime.evaluate", json!({"expression":expression}))
            .await
    }

    fn calls(&self, method: &str) -> usize {
        let browser = self.browser.lock().unwrap();
        browser.calls.iter().filter(|call| call.0 == method).count()
    }
}

const CHROME: &str = "/opt/google/chrome/chrome";

// ── Attaching to a running browser ──────────────────────────────────────

#[tokio::test]
async fn an_unattached_browser_names_the_prepare_call_that_then_works() {
    let f = fixture(CHROME, |_, _| {}).await;
    let run = session("attach");
    let refused = f.state(&run).await;
    assert_eq!(refused["refusal"]["code"], "browser_consent_required");
    let next = &refused["refusal"]["detail"]["next_call"];
    assert_eq!(next["tool"], "browser_prepare");
    assert_eq!(f.server.accepted_connections(), 0, "state never connects");

    let prepared = f.prepare(&run, next["arguments"].clone()).await;
    assert_eq!(
        prepared["action"], "attached_existing_profile",
        "{prepared}"
    );
    assert_eq!(prepared["prepared_pid"], PID);
    assert_eq!(
        prepared["side_effects"],
        json!({"launched_browser":false, "created_profile":false})
    );
    assert!(f.host.asked.load(Ordering::SeqCst));

    let state = f.state(&run).await;
    assert_eq!(state["binding_quality"], "exact");
    assert_eq!(state["endpoint_access_class"], "existing_profile_approved");
    let tabs = state["tabs"].as_array().unwrap();
    let seen: Vec<_> = tabs.iter().map(|t| (&t["title"], &t["active"])).collect();
    assert_eq!(
        seen,
        [
            (&json!("Alpha"), &json!(false)),
            (&json!("Beta"), &json!(true))
        ]
    );
    assert!(!state.to_string().contains("\"page\""), "no CDP target ids");
}

#[tokio::test]
async fn an_off_remote_debugging_setting_is_reported_with_the_user_s_step() {
    let f = fixture(CHROME, |os, _| os.ports.clear()).await;
    let refusal = f.attach(&session("off")).await["refusal"].take();
    assert_eq!(refusal["code"], "browser_requires_setup");
    assert_eq!(refusal["detail"]["reason"], "remote_debugging_off");
    let message = refusal["message"].as_str().unwrap();
    assert!(
        message.contains("chrome://inspect/#remote-debugging"),
        "{message}"
    );
    assert!(
        !f.host.asked.load(Ordering::SeqCst),
        "nothing to approve yet"
    );
    assert_eq!(f.server.accepted_connections(), 0);
}

/// macOS 27 keeps apps out of each other's data folders.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_profile_is_not_called_remote_debugging_off() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(CHROME, |_, _| {}).await;
    let file = f.os.profile.path().join("DevToolsActivePort");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        return; // root reads everything
    }
    let refusal = f.attach(&session("unreadable")).await["refusal"].take();
    assert_eq!(refusal["code"], "browser_requires_setup");
    assert_eq!(refusal["detail"]["reason"], "browser_profile_unreadable");
}

#[tokio::test]
async fn a_stale_active_port_file_never_leads_to_another_process() {
    // Something else now listens on the port the profile's file names.
    let f = fixture(CHROME, |os, _| os.ports = vec![1]).await;
    let refused = f.attach(&session("stale")).await;
    assert_eq!(refused["refusal"]["code"], "browser_requires_setup");
    assert_eq!(f.server.accepted_connections(), 0);
}

#[tokio::test]
async fn a_host_that_declines_keeps_the_browser_untouched() {
    let f = fixture(CHROME, |_, host| host.declines = true).await;
    let refused = f.attach(&session("declined")).await;
    assert_eq!(refused["refusal"]["code"], "browser_consent_required");
    assert_eq!(f.server.accepted_connections(), 0);
}

#[tokio::test]
async fn a_standard_runtime_without_a_grant_or_host_refuses_first() {
    let f = fixture(CHROME, |_, _| {}).await;
    let engine = BrowserEngine::new(f.os.clone());
    let result = BrowserPrepareTool::new(engine)
        .invoke(json!({"pid":PID, "window_id":7, "session":session("grant"),
            "strategy":{"kind":"existing_profile"}}))
        .await;
    let detail = &data(&result)["refusal"]["detail"];
    assert_eq!(detail["reason"], "launch_grant_required");
    assert_eq!(detail["launch_grant"], "existing-profile");
}

#[tokio::test]
async fn a_prompt_that_would_interrupt_the_user_needs_foreground_delivery() {
    let f = fixture(CHROME, |os, _| os.prompt_activates = true).await;
    let run = session("prompt");
    let refused = f.attach(&run).await;
    assert_eq!(refused["code"], "background_unavailable", "{refused}");
    assert_eq!(
        refused["refusal"]["detail"]["reason"],
        "prompt_needs_foreground"
    );
    assert_eq!(f.server.accepted_connections(), 0);
    let accepted = f
        .prepare(
            &run,
            json!({"pid":PID, "window_id":7, "delivery_mode":"foreground",
                "strategy":{"kind":"existing_profile"}}),
        )
        .await;
    assert_eq!(accepted["status"], "ok", "{accepted}");
}

#[tokio::test]
async fn a_browser_started_with_a_debugging_port_shows_no_prompt() {
    let f = fixture(CHROME, |os, _| {
        os.prompt_activates = true;
        os.args.push("--remote-debugging-port=9222".into());
    })
    .await;
    assert_eq!(f.attach(&session("port")).await["status"], "ok");
}

#[tokio::test]
async fn a_declined_browser_prompt_is_not_asked_again() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dials = Arc::new(AtomicUsize::new(0));
    let counted = dials.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.read(&mut [0; 1024]).await;
            let reply = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
            let _ = stream.write_all(reply).await;
        }
    });
    let f = fixture(CHROME, |os, _| {
        os.ports = vec![port];
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/x");
        write_active_port(os.profile.path(), &url);
    })
    .await;
    let refused = f.attach(&session("403")).await;
    assert_eq!(refused["refusal"]["code"], "browser_consent_revoked");
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sessions_share_one_connection_and_cannot_end_each_other_s() {
    let f = fixture(CHROME, |_, _| {}).await;
    let (first, second) = (session("first"), session("second"));
    let one = f.tab(&first).await;
    let two = f.tab(&second).await;
    assert_eq!(f.server.accepted_connections(), 1, "one prompt for both");
    let mut borrowed = one.clone();
    borrowed["session"] = json!(second);
    let (_, refused) = f.eval(&borrowed, "1").await;
    assert_eq!(refused["refusal"]["code"], "browser_binding_stale");

    crate::session::fire_session_end(&first);
    let (_, ended) = f.eval(&one, "1").await;
    assert_eq!(ended["refusal"]["code"], "browser_binding_stale");
    assert!(f.eval(&two, "1").await.0);
    crate::session::fire_session_end(&second);
    // Nothing keeps the approved connection after its last session.
    assert_eq!(f.attach(&session("third")).await["status"], "ok");
    assert_eq!(f.server.accepted_connections(), 2);
}

#[tokio::test]
async fn processes_without_devtools_are_refused_by_name() {
    for (identity, args, code, words) in [
        (
            "/usr/lib/firefox/firefox",
            "",
            "browser_route_unavailable",
            "Firefox",
        ),
        (
            "Safari com.apple.Safari",
            "",
            "browser_route_unavailable",
            "Safari",
        ),
        (
            "/usr/bin/gedit",
            "",
            "browser_route_unavailable",
            "not a Chromium",
        ),
        (
            CHROME,
            "--type=renderer",
            "browser_wrong_target_refused",
            "main process",
        ),
    ] {
        let f = fixture(identity, |os, _| os.args.push(args.into())).await;
        for reply in [
            f.attach(&session("no")).await,
            f.state(&session("no")).await,
        ] {
            assert_eq!(reply["refusal"]["code"], code, "{identity}");
            let message = reply["refusal"]["message"].as_str().unwrap();
            assert!(message.contains(words), "{message}");
        }
    }
}

// ── Electron apps ───────────────────────────────────────────────────────

#[tokio::test]
async fn an_electron_app_with_an_endpoint_binds_without_preparing() {
    let f = fixture("electron", |os, _| {
        let profile = os.profile.path().display();
        os.args.push(format!("--user-data-dir={profile}"));
    })
    .await;
    f.browser.lock().unwrap().pages.truncate(1);
    let run = session("electron");
    let state = f.state(&run).await;
    assert_eq!(state["binding_route"], "embedded_single_page", "{state}");
    assert_eq!(state["endpoint_access_class"], "embedded_application");
    assert_eq!(state["tabs"][0]["active"], true);
    let prepared = f.prepare(&run, json!({"pid":PID})).await;
    assert_eq!(prepared["action"], "already_prepared");
    assert!(prepared["lifecycle"].is_null());
}

#[tokio::test]
async fn an_electron_app_without_an_endpoint_names_the_isolated_copy() {
    let f = fixture("electron", |os, _| os.ports.clear()).await;
    let refusal = f.state(&session("closed")).await["refusal"].take();
    assert_eq!(refusal["code"], "browser_requires_setup");
    let detail = &refusal["detail"];
    assert_eq!(detail["reason"], "embedded_application_endpoint_closed");
    let next = &detail["next_call"]["arguments"];
    assert_eq!(next["profile"]["mode"], "isolated_new");
    assert_eq!(next["allow_launch"], true);
}

// ── Isolated browsers ───────────────────────────────────────────────────

#[tokio::test]
async fn an_isolated_browser_and_its_profile_end_with_the_session() {
    let f = fixture(CHROME, |_, _| {}).await;
    let (run, transport) = (session("isolated"), session("transport"));
    crate::session::activate_session(
        &run,
        None,
        &transport,
        false,
        crate::session::SessionTransport::McpStdio,
        crate::session::SessionClientKind::Mcp,
    )
    .unwrap();
    let request = json!({"allow_launch":true, "profile":{"mode":"isolated_new"},
        "_transport_session_id":transport});
    let prepared = f.prepare(&run, request).await;
    assert_eq!(
        prepared["action"], "launched_isolated_browser",
        "{prepared}"
    );
    let pid = prepared["prepared_pid"].as_i64().unwrap();
    assert_eq!(pid, PID + 1, "the pid the browser itself reports");
    let life = &prepared["lifecycle"];
    assert_eq!(life["process_ends_with_session"], true);
    assert_eq!(life["profile_persists_after_session"], false);
    assert_eq!(
        prepared["side_effects"],
        json!({"launched_browser":true, "created_profile":true})
    );
    assert_eq!(f.os.running.load(Ordering::SeqCst), 1);

    let owned = |session: &str| {
        let args = json!({"session":session, "pid":pid, "window_id":7});
        let tool = GetBrowserStateTool::new(f.engine.clone());
        async move {
            tool.protected_resource_ownership("private_observation", &args)
                .await
        }
    };
    assert_eq!(owned(&run).await, ProtectedResourceOwnership::DriverOwned);
    assert_eq!(owned("other").await, ProtectedResourceOwnership::UserOwned);

    crate::session::end_session(&run);
    assert_eq!(f.os.running.load(Ordering::SeqCst), 0);
    assert_eq!(owned(&run).await, ProtectedResourceOwnership::UserOwned);
}

#[tokio::test]
async fn a_named_profile_stays_for_a_later_launch() {
    let f = fixture(CHROME, |_, _| {}).await;
    let name = session("named");
    let request = json!({"allow_launch":true, "profile":{"mode":"isolated_named", "name":name}});
    for created in [true, false] {
        let run = session("named-run");
        let prepared = f.prepare(&run, request.clone()).await;
        assert_eq!(prepared["side_effects"]["created_profile"], created);
        crate::session::fire_session_end(&run);
        assert_eq!(f.os.running.load(Ordering::SeqCst), 0);
    }
    let root = std::env::var_os("CUA_DRIVER_BROWSER_PROFILE_ROOT").unwrap();
    std::fs::remove_dir_all(PathBuf::from(root).join(name)).unwrap();
}

#[tokio::test]
async fn nothing_launches_without_allow_launch_and_a_valid_profile() {
    let f = fixture(CHROME, |_, _| {}).await;
    let existing = json!({"kind":"existing_profile"});
    for request in [
        json!({"pid":PID}),
        json!({"pid":PID, "profile":{"mode":"isolated_new"}}),
        json!({"pid":PID, "allow_launch":true}),
        json!({"allow_launch":true, "profile":{"mode":"isolated_named", "name":"../user"}}),
        json!({"allow_launch":true, "profile":{"mode":"isolated_named", "name":""}}),
        json!({"allow_launch":true, "profile":{"mode":"default"}}),
        json!({"allow_launch":true, "profile":{"mode":"isolated_new"}, "strategy":"existing_profile"}),
        json!({"pid":PID, "window_id":7, "allow_launch":true, "strategy":existing}),
        json!({"pid":PID, "window_id":7, "profile":{"mode":"isolated_new"}, "strategy":existing}),
        json!({"pid":PID, "strategy":existing}),
    ] {
        let reply = f.prepare(&session("no-launch"), request.clone()).await;
        assert_ne!(reply["status"], "ok", "{request}: {reply}");
    }
    assert_eq!(f.os.running.load(Ordering::SeqCst), 0);
    assert_eq!(f.server.accepted_connections(), 0);
}

// ── Binding windows ─────────────────────────────────────────────────────

#[tokio::test]
async fn binding_again_keeps_ids_and_drops_closed_tabs() {
    let f = fixture(CHROME, |_, _| {}).await;
    let run = session("rebind");
    f.tab(&run).await;
    let before = f.state(&run).await;
    f.browser.lock().unwrap().pages = vec![
        ("c", "Gamma", Some((1, AT))),
        ("b", "Beta", Some((1, AT))),
        ("panel", "Side panel", None),
    ];
    let refresh = json!({"pid":PID, "window_id":7, "session":run,
        "refresh_target_id":before["target_id"]});
    let state = GetBrowserStateTool::new(f.engine.clone());
    let after = data(&state.invoke(refresh.clone()).await);
    assert_eq!(after["target_id"], before["target_id"]);
    let tabs = after["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2, "a side panel is no tab: {after}");
    assert_eq!(tabs[1]["tab_id"], before["tabs"][1]["tab_id"]);
    assert_ne!(tabs[0]["tab_id"], before["tabs"][0]["tab_id"]);

    let mut closed = json!({"session":run, "target_id":before["target_id"]});
    closed["tab_id"] = before["tabs"][0]["tab_id"].clone();
    let (_, gone) = f.eval(&closed, "1").await;
    assert_eq!(gone["refusal"]["code"], "browser_tab_not_found");

    let mut other = refresh;
    other["window_id"] = json!(8);
    let moved = data(&state.invoke(other).await);
    assert_eq!(moved["refusal"]["code"], "browser_wrong_target_refused");
}

#[tokio::test]
async fn a_window_the_process_does_not_own_is_refused() {
    let f = fixture(CHROME, |os, _| os.windows.lock().unwrap()[0].id = 9).await;
    let refused = f.attach(&session("window")).await;
    assert_eq!(refused["refusal"]["code"], "browser_wrong_target_refused");
    assert_eq!(f.server.accepted_connections(), 0);
}

#[tokio::test]
async fn binding_needs_a_session_and_a_whole_window_anchor() {
    let f = fixture(CHROME, |_, _| {}).await;
    let tool = GetBrowserStateTool::new(f.engine.clone());
    for args in [
        json!({"pid":PID, "session":"s"}),
        json!({"window_id":7, "session":"s"}),
        json!({"pid":PID, "window_id":7, "session":"s", "refresh_target_id":""}),
        json!({"pid":PID, "window_id":7, "session":"s", "include_screenshot":true}),
    ] {
        assert_eq!(data(&tool.invoke(args).await)["code"], "invalid_arguments");
    }
    for args in [
        json!({"pid":PID, "window_id":7}),
        json!({"pid":PID, "window_id":7, "_session_id":"default"}),
    ] {
        assert_eq!(tool.invoke(args).await.is_error, Some(true));
    }
}

#[tokio::test]
async fn no_browser_tool_waits_in_the_desktop_lane() {
    let f = fixture(CHROME, |_, _| {}).await;
    let mut registry = crate::tool::ToolRegistry::new();
    super::tools::register_browser_tools(&f.engine, &mut registry);
    let mut names: Vec<_> = registry.tool_names().collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["browser_cdp", "browser_prepare", "get_browser_state"]
    );
    for name in names {
        for args in [
            json!({}),
            json!({"pid":10, "window_id":20, "scope":"desktop"}),
            json!({"pid":10, "delivery_mode":"foreground"}),
        ] {
            assert!(!crate::tool::requires_desktop_coordination(
                name, &args, false
            ));
        }
    }
}

// ── Tab commands ────────────────────────────────────────────────────────

#[tokio::test]
async fn commands_use_one_attachment_and_one_round_trip_each() {
    let f = fixture(CHROME, |_, _| {}).await;
    let tab = f.tab(&session("commands")).await;
    for expression in ["1", "2", "3"] {
        let (ok, reply) = f.eval(&tab, expression).await;
        assert!(ok);
        assert_eq!(reply["result"]["result"]["value"], expression);
    }
    assert_eq!(f.calls("Target.attachToTarget"), 1);
    // Without a manifest no command asks for the page's address.
    assert_eq!(f.calls("Page.getFrameTree"), 0);
    let calls = f.browser.lock().unwrap().calls.clone();
    let evaluated: Vec<_> = calls.iter().rev().take(3).map(|c| c.0.as_str()).collect();
    assert_eq!(evaluated, ["Runtime.evaluate"; 3]);

    for (method, params) in [
        ("DOM.setFileInputFiles", json!({})),
        ("Page.navigate", json!({"url":"file:///etc/passwd"})),
        (
            "Page.captureScreenshot",
            json!({"captureBeyondViewport":true}),
        ),
    ] {
        assert!(!f.cdp(&tab, method, params).await.0, "{method}");
        assert_eq!(f.calls(method), 0, "{method} never reaches the browser");
    }
    let (ok, reply) = f.eval(&tab, "return 1").await;
    assert_eq!((ok, &reply["code"]), (false, &json!("illegal_return")));
}

#[tokio::test]
async fn a_command_its_navigation_interrupted_reports_the_new_document() {
    let f = fixture(CHROME, |_, _| {}).await;
    let tab = f.tab(&session("navigation")).await;
    let (ok, reply) = f.eval(&tab, "location.href = '/next'").await;
    assert!(ok, "{reply}");
    assert_eq!(reply["interrupted_by_navigation"], true);
    assert_eq!(reply["nav_epoch"], 1);
    assert_eq!(f.calls("Runtime.evaluate"), 1, "never sent twice");
}

#[tokio::test]
async fn a_tab_that_just_opened_is_read_once_its_first_document_commits() {
    let f = fixture(CHROME, |_, _| {}).await;
    let session = session("first-document");
    let ids = f.tab(&session).await;
    f.browser.lock().unwrap().url.clear();
    let id = |name: &str| ids[name].as_str().unwrap();
    let (target, tab) = f
        .engine
        .tab(&session, id("target_id"), id("tab_id"))
        .unwrap();
    let started = std::time::Instant::now();
    let url = f.engine.live_url(&target, &tab).await.unwrap();
    assert_eq!(url, "https://a.test/first");
    assert!(
        started.elapsed().as_secs() < 3,
        "the commit was already seen"
    );
}

#[tokio::test]
async fn an_open_dialog_blocks_every_command_but_its_answer() {
    let f = fixture(CHROME, |_, _| {}).await;
    let tab = f.tab(&session("dialog")).await;
    let no_dialog = f.cdp(&tab, "Page.handleJavaScriptDialog", json!({"accept":true}));
    assert!(!no_dialog.await.0);
    // The command that opens the dialog returns instead of waiting for it.
    for expression in ["confirm('?')", "1"] {
        let (_, reply) = f.eval(&tab, expression).await;
        let refusal = &reply["refusal"];
        assert_eq!(refusal["code"], "browser_action_unavailable");
        assert_eq!(refusal["detail"]["dialog"]["kind"], "confirm");
    }
    assert_eq!(f.calls("Runtime.evaluate"), 1);
    let answer = f.cdp(&tab, "Page.handleJavaScriptDialog", json!({"accept":false}));
    assert!(answer.await.0);
    assert!(f.eval(&tab, "1").await.0);
}

#[tokio::test]
async fn trusted_input_that_raises_the_window_needs_foreground_delivery() {
    let f = fixture(CHROME, |os, _| os.input_activates = true).await;
    let mut tab = f.tab(&session("input")).await;
    let text = json!({"text":"hi"});
    for method in ["Input.insertText", "Page.bringToFront"] {
        let (_, refused) = f.cdp(&tab, method, text.clone()).await;
        assert_eq!(refused["refusal"]["code"], "background_unavailable");
        assert_eq!(f.calls(method), 0);
    }
    tab["delivery_mode"] = json!("foreground");
    assert!(f.cdp(&tab, "Input.insertText", text).await.0);
}

#[tokio::test]
async fn a_pdf_s_accessibility_tree_includes_its_viewer() {
    let f = fixture(CHROME, |_, _| {}).await;
    let tab = f.tab(&session("pdf")).await;
    let method = "Accessibility.getFullAXTree";
    let (_, page) = f.cdp(&tab, method, json!({})).await;
    assert!(page["pdf_viewer"].is_null(), "only for a PDF");
    f.browser.lock().unwrap().pdf = true;
    let (_, page) = f.cdp(&tab, method, json!({})).await;
    assert_eq!(page["result"]["nodes"][0]["role"]["value"], "Iframe");
    let viewer = &page["pdf_viewer"]["nodes"][0];
    assert_eq!(viewer["name"]["value"], "Page 1");
    let attached = f
        .browser
        .lock()
        .unwrap()
        .calls
        .iter()
        .rev()
        .find_map(|call| (call.0 == "Target.setAutoAttach").then(|| call.2["autoAttach"].clone()));
    assert_eq!(attached, Some(json!(false)), "the frame is detached again");
}

#[tokio::test]
async fn a_closed_browser_makes_its_targets_stale() {
    let f = fixture(CHROME, |_, _| {}).await;
    let run = session("closed");
    let tab = f.tab(&run).await;
    let Fixture { engine, server, .. } = f;
    drop(server);
    let mut args = tab.clone();
    args["method"] = json!("Runtime.evaluate");
    args["params"] = json!({"expression":"1"});
    let tool = BrowserCdpTool::new(engine);
    let mut reply = data(&tool.invoke(args.clone()).await);
    if reply["refusal"].is_null() {
        reply = data(&tool.invoke(args).await);
    }
    assert_eq!(reply["refusal"]["code"], "browser_binding_stale", "{reply}");
}

// ── What an approval covers ─────────────────────────────────────────────

#[tokio::test]
async fn an_approval_covers_one_tab_and_origin_without_its_address() {
    let f = fixture(CHROME, |_, _| {}).await;
    let mut args = f.tab(&session("scope")).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    args["method"] = json!("Page.navigate");
    args["params"] = json!({"url":"https://b.test/next?token=secret"});
    let adapter = "browser_bound_input";
    let scope = tool.protected_resource_scope(adapter, &args).await;
    let scope = scope.unwrap().unwrap();
    assert_eq!(scope["live_origin"], "https://a.test");
    assert_eq!(scope["requested_origin"], "https://b.test");
    assert_eq!(scope["action_class"], "navigation");
    assert!(!scope.to_string().contains("secret"), "{scope}");

    // A dialog blocks the page, so the browser names its address.
    f.eval(&args, "confirm('?')").await;
    let frame_trees = f.calls("Page.getFrameTree");
    let blocked = tool.protected_resource_scope(adapter, &args).await;
    assert_eq!(blocked.unwrap().unwrap()["live_origin"], "https://a.test");
    assert_eq!(f.calls("Page.getFrameTree"), frame_trees);

    args["target_id"] = json!("bt-gone");
    assert!(tool.protected_resource_scope(adapter, &args).await.is_err());
}

/// Browser calls through the dispatcher of a runtime with a manifest.
struct Bounded {
    registry: crate::tool::ToolRegistry,
    context: Arc<crate::session_authorization::EffectiveAuthorizationContext>,
    session: String,
}

impl Bounded {
    fn new(f: &Fixture) -> Self {
        Self::with_manifest(
            f,
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    existing_profiles: [{pid: 41, window_id: 7}]
    origins: ["https://a.test"]
allow:
  tools: [get_browser_state, browser_prepare, browser_cdp]
"#,
        )
    }

    fn with_manifest(f: &Fixture, manifest: &str) -> Self {
        use crate::authorization::PermissionMode::Bounded;
        use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
        use std::time::Duration;
        let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        std::fs::write(file.path(), manifest).unwrap();
        let manifest = crate::session_manifest::load_manifest(file.path()).unwrap();
        let (hour, idle) = (Duration::from_secs(3600), Duration::from_secs(300));
        let ceiling =
            SessionModeCeiling::for_trusted_sessions([Bounded], false, hour, idle).unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(Bounded, Some(Arc::new(manifest)))
            .unwrap();
        let mut registry = crate::tool::ToolRegistry::new();
        super::tools::register_browser_tools(&f.engine, &mut registry);
        Self {
            registry,
            context,
            session: session("manifest"),
        }
    }

    async fn call(&self, tool: &str, mut args: Value) -> Value {
        args["session"] = json!(self.session);
        let context = self.context.clone();
        data(&self.registry.invoke_with_context(tool, args, context).await)
    }

    /// Attach, bind, and return a read of the first tab.
    async fn read(&self) -> Value {
        let attached = self.prepare(7).await;
        assert_eq!(attached["status"], "ok", "{attached}");
        let window = json!({"pid":PID, "window_id":7});
        let state = self.call("get_browser_state", window).await;
        json!({"target_id":state["target_id"], "tab_id":state["tabs"][0]["tab_id"],
            "method":"Accessibility.getFullAXTree"})
    }

    async fn prepare(&self, window_id: u64) -> Value {
        let strategy = json!({"kind":"existing_profile"});
        let window = json!({"pid":PID, "window_id":window_id, "strategy":strategy});
        self.call("browser_prepare", window).await
    }
}

#[tokio::test]
async fn a_manifest_confines_the_window_and_the_origins() {
    let f = fixture(CHROME, |_, _| {}).await;
    let bounded = Bounded::new(&f);
    let outside = bounded.prepare(8).await;
    assert_ne!(outside["status"], "ok", "{outside}");
    assert_eq!(f.server.accepted_connections(), 0);

    let read = bounded.read().await;
    assert!(
        !f.host.asked.load(Ordering::SeqCst),
        "the manifest approved it"
    );
    let allowed = bounded.call("browser_cdp", read.clone()).await;
    assert_eq!(allowed["status"], "ok", "{allowed}");
    // The page navigated somewhere the manifest does not name.
    f.browser.lock().unwrap().url = "https://bank.test/".into();
    let refused = bounded.call("browser_cdp", read).await;
    assert_eq!(
        refused["refusal"]["code"],
        "bounded_resource_outside_manifest"
    );
    assert_eq!(f.calls("Accessibility.getFullAXTree"), 1);
}

/// The dispatcher approves a command before the command's turn comes.
#[tokio::test]
async fn a_tab_that_left_its_origins_while_a_command_waited_is_refused() {
    let f = fixture(CHROME, |_, _| {}).await;
    let bounded = Bounded::new(&f);
    let read = bounded.read().await;
    let id = |name: &str| read[name].as_str().unwrap().to_owned();
    let run = bounded.context.runtime_session_key(&bounded.session);
    let (target, tab) = f.engine.tab(&run, &id("target_id"), &id("tab_id")).unwrap();
    target.conn.page_session(&tab.page).await.unwrap();
    let turns = target.conn.pages().commands(&tab.page);
    let turn = turns.lock().await;
    let holders = Arc::strong_count(&turns);
    let navigate = async {
        while Arc::strong_count(&turns) == holders {
            tokio::task::yield_now().await;
        }
        f.browser.lock().unwrap().url = "https://bank.test/".into();
        drop(turn);
    };
    let (refused, ()) = tokio::join!(bounded.call("browser_cdp", read.clone()), navigate);
    assert_eq!(refused["refusal"]["code"], "browser_origin_outside_scope");
    assert_eq!(f.calls("Accessibility.getFullAXTree"), 0);
}

#[tokio::test]
async fn malformed_existing_profile_arguments_return_invalid_arguments() {
    let f = fixture(CHROME, |_, _| {}).await;
    let existing = json!({"kind":"existing_profile"});
    for request in [
        json!({"pid":PID, "strategy":existing}),
        json!({"window_id":7, "strategy":existing}),
        json!({"pid":PID, "window_id":"7", "strategy":existing}),
        json!({"pid":PID, "window_id":7, "allow_launch":true, "strategy":existing}),
        json!({"pid":PID, "window_id":7, "profile":{"mode":"isolated_new"}, "strategy":existing}),
        json!({"pid":PID, "window_id":7, "strategy":"existing_profile"}),
        json!({"pid":PID, "window_id":7, "strategy":{"kind":"existing_profile", "extra":1}}),
    ] {
        let mut args = json!({"session": session("bad-existing")});
        args.as_object_mut()
            .unwrap()
            .extend(request.as_object().unwrap().clone());
        let raw = BrowserPrepareTool::new(f.engine.clone()).invoke(args).await;
        assert_eq!(raw.is_error, Some(true), "{request}");
        let reply = data(&raw);
        assert_eq!(reply["code"], "invalid_arguments", "{request}: {reply}");
        assert!(reply["refusal"].is_null(), "{request}: {reply}");
    }
    assert_eq!(f.server.accepted_connections(), 0);
}

#[tokio::test]
async fn not_attached_without_grant_is_gate_aware_and_omits_existing_profile_next_call() {
    let f = fixture("Microsoft Edge com.microsoft.edgemac", |_, _| {}).await;
    let engine = BrowserEngine::new(f.os.clone());
    let run = session("no-grant");
    let refused = data(
        &GetBrowserStateTool::new(engine)
            .invoke(json!({"pid":PID, "window_id":7, "session":run}))
            .await,
    );
    let refusal = &refused["refusal"];
    assert_eq!(refusal["code"], "browser_consent_required", "{refused}");
    let detail = &refusal["detail"];
    assert_eq!(detail["reason"], "launch_grant_required", "{refused}");
    assert_eq!(detail["launch_grant"], "existing-profile");
    assert_eq!(detail["settings_page"], "edge://inspect/#remote-debugging");
    assert!(
        detail.get("next_call").is_none(),
        "must not tell agents next_call: existing_profile without grant: {detail}"
    );
    let message = refusal["message"].as_str().unwrap();
    for expected in [
        "--grant existing-profile",
        "embedding authorization host",
        "edge://inspect/#remote-debugging",
        "isolated_new",
        "computer",
    ] {
        assert!(message.contains(expected), "{expected} missing: {message}");
    }
    let alternatives = detail["alternatives"].as_array().unwrap();
    assert_eq!(alternatives.len(), 2);
    assert_eq!(
        alternatives[0]["arguments"]["profile"]["mode"],
        "isolated_new"
    );
    assert_eq!(alternatives[1]["tool"], "get_window_state");
    assert_eq!(f.server.accepted_connections(), 0);
}

#[tokio::test]
async fn not_attached_outside_bounded_manifest_omits_existing_profile_next_call() {
    let f = fixture(CHROME, |os, _| {
        os.windows.lock().unwrap().push(NativeWindow {
            id: 8,
            title: "Other - Browser".into(),
            bounds: AT,
        });
    })
    .await;
    // Allow observing window 8 via desktop.windows while limiting existing_profiles to window 7.
    let bounded = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  desktop:
    windows: [{pid: 41, window_id: 8}]
  browser:
    existing_profiles: [{pid: 41, window_id: 7}]
allow:
  tools: [get_browser_state, browser_prepare]
"#,
    );
    let refused = bounded
        .call("get_browser_state", json!({"pid":PID, "window_id":8}))
        .await;
    let detail = &refused["refusal"]["detail"];
    assert_eq!(
        refused["refusal"]["code"], "browser_consent_required",
        "{refused}"
    );
    assert_eq!(
        detail["reason"], "existing_profile_not_authorized",
        "{refused}"
    );
    assert!(detail.get("next_call").is_none(), "{detail}");
}

#[tokio::test]
async fn same_bounds_windows_bind_by_visible_tab_instead_of_background_tab() {
    let f = fixture(CHROME, |os, _| {
        os.windows.lock().unwrap()[0].title = "Inbox - Google Chrome".into();
        let mut browser = os.browser.lock().unwrap();
        browser.pages = vec![
            ("a1", "Inbox", Some((1, AT))),
            ("a2", "Notes", Some((1, AT))),
            ("b1", "Inbox", Some((2, AT))),
            ("b2", "Docs", Some((2, AT))),
        ];
        browser.visible.insert("a1", true);
        browser.visible.insert("a2", false);
        browser.visible.insert("b1", false);
        browser.visible.insert("b2", true);
    })
    .await;
    let run = session("same-bounds");
    assert_eq!(f.attach(&run).await["status"], "ok");
    let state = f.state(&run).await;
    assert_eq!(state["status"], "ok", "{state}");
    let titles: Vec<_> = state["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Inbox", "Notes"]);
    assert_eq!(state["tabs"][0]["active"], true);
    assert_eq!(state["tabs"][1]["active"], false);
    // Only the two title-matching tabs needed probing, and both detached cleanly.
    assert_eq!(f.calls("Target.attachToTarget"), 2);
    assert_eq!(f.calls("Target.detachFromTarget"), 2);
}

#[tokio::test]
async fn duplicate_tab_titles_in_one_window_resolve_active_tab_by_visibility() {
    let f = fixture(CHROME, |os, _| {
        os.windows.lock().unwrap()[0].title = "Inbox - Google Chrome".into();
        let mut browser = os.browser.lock().unwrap();
        browser.pages = vec![
            ("a1", "Inbox", Some((1, AT))),
            ("a2", "Inbox", Some((1, AT))),
        ];
        browser.visible.insert("a1", false);
        browser.visible.insert("a2", true);
    })
    .await;
    let run = session("dup-title");
    assert_eq!(f.attach(&run).await["status"], "ok");
    let state = f.state(&run).await;
    assert_eq!(state["status"], "ok", "{state}");
    assert_eq!(state["tabs"][0]["active"], false);
    assert_eq!(state["tabs"][1]["active"], true);
    assert_eq!(f.calls("Target.attachToTarget"), 2);
    assert_eq!(f.calls("Target.detachFromTarget"), 2);
}

#[tokio::test]
async fn bounded_manifest_skips_visibility_probing_on_same_bounds_windows() {
    let f = fixture(CHROME, |os, _| {
        os.windows.lock().unwrap()[0].title = "Inbox - Google Chrome".into();
        let mut browser = os.browser.lock().unwrap();
        browser.pages = vec![
            ("a1", "Inbox", Some((1, AT))),
            ("a2", "Notes", Some((1, AT))),
            ("b1", "Inbox", Some((2, AT))),
            ("b2", "Docs", Some((2, AT))),
        ];
        browser.visible.insert("a1", true);
        browser.visible.insert("a2", false);
        browser.visible.insert("b1", false);
        browser.visible.insert("b2", true);
    })
    .await;
    let bounded = Bounded::new(&f);
    let attached = bounded.prepare(7).await;
    assert_eq!(attached["status"], "ok", "{attached}");

    let state = bounded
        .call("get_browser_state", json!({"pid":PID, "window_id":7}))
        .await;
    assert_eq!(
        state["refusal"]["code"], "browser_binding_ambiguous",
        "{state}"
    );
    assert_eq!(f.calls("Target.attachToTarget"), 0);
    assert_eq!(f.calls("Runtime.evaluate"), 0);

    // Duplicate tab titles in a single window also skip visibility probing and leave active null.
    f.browser.lock().unwrap().pages = vec![
        ("a1", "Inbox", Some((1, AT))),
        ("a2", "Inbox", Some((1, AT))),
    ];
    let state = bounded
        .call("get_browser_state", json!({"pid":PID, "window_id":7}))
        .await;
    assert_eq!(state["status"], "ok", "{state}");
    assert!(state["tabs"][0]["active"].is_null(), "{state}");
    assert!(state["tabs"][1]["active"].is_null(), "{state}");
    assert_eq!(f.calls("Target.attachToTarget"), 0);
    assert_eq!(f.calls("Runtime.evaluate"), 0);
}
