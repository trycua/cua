// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The three browser tools against a scripted Chromium and a scripted
//! operating system.

use super::mock_cdp::{MockCdpServer, MockEvent, MockReply};
use super::platform::*;
use super::session::BrowserEngine;
use super::tools::{BrowserTool, Kind};
use crate::consent::{
    ApprovalBroker, ConsentAction, ConsentRequest, ProtectedConsentProvider, ProviderDecision,
};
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

    async fn process(&self, _: i64) -> Option<BrowserProcess> {
        Some(BrowserProcess {
            classification: BrowserClassification::of(self.identity, false, &self.args),
            args: self.args.clone(),
        })
    }

    async fn process_fingerprint(&self, pid: i64) -> Option<ProcessFingerprint> {
        Some(ProcessFingerprint {
            pid,
            start_time: Some(1),
            executable: Some("/opt/browser".into()),
        })
    }

    async fn windows(&self, _: i64) -> Option<Vec<NativeWindow>> {
        Some(self.windows.lock().unwrap().clone())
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

fn engine(os: Arc<Os>, host: Option<Arc<Host>>) -> Arc<BrowserEngine> {
    let host = host.map(|host| host as Arc<dyn ProtectedConsentProvider>);
    let broker = Arc::new(ApprovalBroker::new(host));
    BrowserEngine::new_with_runtime_services(os, broker, Arc::default())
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
        engine: engine(os.clone(), Some(host.clone())),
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
            &BrowserTool::new(Kind::Prepare, self.engine.clone())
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
            &BrowserTool::new(Kind::State, self.engine.clone())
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
        let result = BrowserTool::new(Kind::Cdp, self.engine.clone())
            .invoke(args)
            .await;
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
    let engine = engine(f.os.clone(), None);
    let result = BrowserTool::new(Kind::Prepare, engine)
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
    let points = record_window_cursor(&f);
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
    assert_eq!(*points.lock().unwrap(), [(run.clone(), pid, 7)]);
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
        let tool = BrowserTool::new(Kind::State, f.engine.clone());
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
    let state = BrowserTool::new(Kind::State, f.engine.clone());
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
    let tool = BrowserTool::new(Kind::State, f.engine.clone());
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
    let url = f.engine.live_url(&target.cdp, &tab).await.unwrap();
    assert_eq!(url, "https://a.test/first");
    assert!(
        started.elapsed().as_secs() < 3,
        "the commit was already seen"
    );
}

#[tokio::test]
async fn an_open_dialog_blocks_every_command_but_its_answer() {
    let f = fixture(CHROME, |_, _| {}).await;
    let run = session("dialog");
    let tab = f.tab(&run).await;
    let points = record_window_cursor(&f);
    let no_dialog = f.cdp(&tab, "Page.handleJavaScriptDialog", json!({"accept":true}));
    assert!(!no_dialog.await.0);
    assert!(points.lock().unwrap().is_empty());
    // The command that opens the dialog returns instead of waiting for it.
    for expression in ["confirm('?')", "1"] {
        let (_, reply) = f.eval(&tab, expression).await;
        let refusal = &reply["refusal"];
        assert_eq!(refusal["code"], "browser_action_unavailable");
        assert_eq!(refusal["detail"]["dialog"]["kind"], "confirm");
    }
    assert_eq!(f.calls("Runtime.evaluate"), 1);
    // Only the command that opened the dialog was sent.
    assert_eq!(points.lock().unwrap().len(), 1);
    points.lock().unwrap().clear();
    let answer = f.cdp(&tab, "Page.handleJavaScriptDialog", json!({"accept":false}));
    assert!(answer.await.0);
    assert_eq!(*points.lock().unwrap(), [(run, PID, 7)]);
    assert!(f.eval(&tab, "1").await.0);
}

fn record_window_cursor(f: &Fixture) -> Arc<Mutex<Vec<(String, i64, u64)>>> {
    let points = Arc::new(Mutex::new(Vec::new()));
    let seen = points.clone();
    f.engine.set_window_cursor(move |session, pid, window| {
        seen.lock().unwrap().push((session.to_owned(), pid, window));
    });
    points
}

#[tokio::test]
async fn browser_feedback_follows_the_bound_window_without_probing_the_page() {
    let f = fixture(CHROME, |_, _| {}).await;
    let run = session("cursor");
    let points = record_window_cursor(&f);
    let point = (run.clone(), PID, 7);
    assert_eq!(f.attach(&run).await["status"], "ok");
    assert!(points.lock().unwrap().is_empty(), "no window is bound yet");
    let tab = f.state(&run).await;
    let bound = std::mem::take(&mut *points.lock().unwrap());
    assert_eq!(bound, [(run.clone(), PID, 7)], "get_browser_state");
    let tab = json!({"session":run, "target_id":tab["target_id"],
        "tab_id":tab["tabs"][0]["tab_id"]});
    let probes = f.calls("Runtime.evaluate");
    let mut other = tab.clone();
    other["session"] = json!(session("other"));
    let (_, refused) = f.eval(&other, "1").await;
    assert_eq!(refused["refusal"]["code"], "browser_binding_stale");
    assert!(points.lock().unwrap().is_empty());
    assert!(
        f.cdp(&tab, "Input.insertText", json!({"text":"hi"}))
            .await
            .0
    );
    let (_, navigation) = f
        .cdp(&tab, "Page.navigate", json!({"url":"https://a.test/next"}))
        .await;
    assert_eq!(navigation["status"], "ok", "{navigation}");
    assert_eq!(f.calls("Page.navigate"), 1);
    assert_eq!(*points.lock().unwrap(), [point.clone(), point]);
    assert_eq!(f.calls("Runtime.evaluate"), probes);
}

#[tokio::test]
async fn trusted_input_that_raises_the_window_needs_foreground_delivery() {
    let f = fixture(CHROME, |os, _| os.input_activates = true).await;
    let mut tab = f.tab(&session("input")).await;
    let points = record_window_cursor(&f);
    let text = json!({"text":"hi"});
    for method in ["Input.insertText", "Page.bringToFront"] {
        let (_, refused) = f.cdp(&tab, method, text.clone()).await;
        assert_eq!(refused["refusal"]["code"], "background_unavailable");
        assert_eq!(f.calls(method), 0);
    }
    assert!(points.lock().unwrap().is_empty());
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
    let tool = BrowserTool::new(Kind::Cdp, engine);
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
    let tool = BrowserTool::new(Kind::Cdp, f.engine.clone());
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
    let page = target.cdp.page(&tab.target).await.unwrap();
    let turn = page.turn.lock().await;
    let navigate = async {
        // The approval reads the address first, then the command waits.
        let reads = || f.calls("Page.getFrameTree");
        let (approved, mut last) = (reads(), 0);
        while last == approved || last != reads() {
            last = reads();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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
        let raw = BrowserTool::new(Kind::Prepare, f.engine.clone())
            .invoke(args)
            .await;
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
    let engine = engine(f.os.clone(), None);
    let run = session("no-grant");
    let refused = data(
        &BrowserTool::new(Kind::State, engine)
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
    // Both title-matching tabs are probed first, then Window B's non-matching
    // tab (because B's matching tab reported hidden); Window A's other tab is
    // skipped, and all three detach cleanly.
    assert_eq!(f.calls("Target.attachToTarget"), 3);
    assert_eq!(f.calls("Target.detachFromTarget"), 3);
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

#[tokio::test]
async fn browser_prepare_returns_additive_target_and_tabs_when_ready() {
    use crate::authorization::PermissionMode::Unrestricted;
    use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
    use std::time::Duration;

    let f = fixture(CHROME, |_, _| {}).await;
    // 1. Without a consent broker (unrestricted, no manifest), attaching an
    //    existing browser emits additive target_id and tabs.
    let engine = engine(f.os.clone(), None);
    let mut registry = crate::tool::ToolRegistry::new();
    super::tools::register_browser_tools(&engine, &mut registry);
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [Unrestricted],
        true,
        Duration::from_secs(3600),
        Duration::from_secs(300),
    )
    .unwrap();
    let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(Unrestricted, None)
        .unwrap();
    let run = session("prepare-ready");
    let attached = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({
                    "session": run,
                    "pid": PID,
                    "window_id": 7,
                    "strategy": {"kind": "existing_profile"},
                }),
                context.clone(),
            )
            .await,
    );
    assert_eq!(attached["status"], "ok", "{attached}");
    assert_eq!(attached["window_id"], 7, "{attached}");
    let target_id = attached["target_id"].as_str().expect("target_id present");
    let tabs = attached["tabs"].as_array().expect("tabs present");
    assert_eq!(tabs.len(), 2, "{attached}");
    assert!(
        !attached.to_string().contains("\"page\""),
        "no CDP target ids"
    );

    // Follow-up get_browser_state remains compatible and retains the same target_id.
    let state = data(
        &registry
            .invoke_with_context(
                "get_browser_state",
                json!({"session": run, "pid": PID, "window_id": 7}),
                context,
            )
            .await,
    );
    assert_eq!(state["target_id"], target_id);

    // 2. Under a manifest allowing get_browser_state + private_observation
    //    (existing_profiles covers window 7), target_id/tabs are emitted even
    //    when a consent broker is installed.
    let bounded = Bounded::new(&f);
    let points = record_window_cursor(&f);
    let manifest_attached = bounded.prepare(7).await;
    let key = bounded.context.runtime_session_key(&bounded.session);
    assert_eq!(*points.lock().unwrap(), [(key, PID, 7)]);
    assert_eq!(manifest_attached["status"], "ok", "{manifest_attached}");
    assert_eq!(manifest_attached["window_id"], 7, "{manifest_attached}");
    assert!(
        manifest_attached["target_id"].as_str().is_some(),
        "{manifest_attached}"
    );
    assert_eq!(
        manifest_attached["tabs"].as_array().map(Vec::len),
        Some(2),
        "{manifest_attached}"
    );

    // 3. Launching a driver-owned isolated browser without a manifest emits
    //    target/tabs even when a consent broker is installed.
    let iso_run = session("prepare-iso-ready");
    let iso = f
        .prepare(
            &iso_run,
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(iso["action"], "launched_isolated_browser", "{iso}");
    assert_eq!(iso["window_id"], 7, "{iso}");
    assert!(iso["target_id"].as_str().is_some(), "{iso}");
    assert_eq!(iso["tabs"].as_array().map(Vec::len), Some(2), "{iso}");
    crate::session::fire_session_end(&iso_run);
}

#[tokio::test]
async fn browser_prepare_omits_target_under_consent_broker_without_manifest() {
    use crate::authorization::PermissionMode::Standard;
    use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
    use std::time::Duration;

    let f = fixture(CHROME, |_, _| {}).await;
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [Standard],
        false,
        Duration::from_secs(3600),
        Duration::from_secs(300),
    )
    .unwrap();
    let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(Standard, None)
        .unwrap();
    let mut registry = crate::tool::ToolRegistry::new();
    super::tools::register_browser_tools(&f.engine, &mut registry);
    let run = session("broker-no-manifest");

    // Fresh attach_existing must not bind or emit target_id/tabs under a broker.
    let attached = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({
                    "session": run,
                    "pid": PID,
                    "window_id": 7,
                    "strategy": {"kind": "existing_profile"},
                }),
                context.clone(),
            )
            .await,
    );
    assert_eq!(attached["status"], "ok", "{attached}");
    assert!(attached.get("target_id").is_none(), "{attached}");
    assert!(attached.get("tabs").is_none(), "{attached}");
    assert_eq!(f.calls("Target.getTargets"), 0);

    // Repeating attach_existing or calling already-prepared prepare before
    // get_browser_state still omits target_id/tabs.
    let repeat = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({
                    "session": run,
                    "pid": PID,
                    "window_id": 7,
                    "strategy": {"kind": "existing_profile"},
                }),
                context.clone(),
            )
            .await,
    );
    assert_eq!(repeat["status"], "ok", "{repeat}");
    assert!(repeat.get("target_id").is_none(), "{repeat}");
    assert!(repeat.get("tabs").is_none(), "{repeat}");

    let already = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({"session": run, "pid": PID}),
                context.clone(),
            )
            .await,
    );
    assert_eq!(already["action"], "already_prepared", "{already}");
    assert!(already.get("target_id").is_none(), "{already}");
    assert!(already.get("tabs").is_none(), "{already}");
    assert_eq!(f.calls("Target.getTargets"), 0);

    // Once get_browser_state binds the window, already-prepared echoes that target.
    let state = data(
        &registry
            .invoke_with_context(
                "get_browser_state",
                json!({"session": run, "pid": PID, "window_id": 7}),
                context.clone(),
            )
            .await,
    );
    let target_id = state["target_id"].as_str().expect("bound target_id");
    let echoed = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({"session": run, "pid": PID}),
                context,
            )
            .await,
    );
    assert_eq!(echoed["action"], "already_prepared", "{echoed}");
    assert_eq!(echoed["target_id"], target_id, "{echoed}");
    assert_eq!(echoed["tabs"].as_array().map(Vec::len), Some(2), "{echoed}");
}

#[tokio::test]
async fn manifest_omits_prepare_target_when_get_browser_state_is_not_allowed() {
    let f = fixture(CHROME, |_, _| {}).await;

    // 1. Manifest omits get_browser_state (even though existing_profiles covers window 7).
    let no_state = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    existing_profiles: [{pid: 41, window_id: 7}]
allow:
  tools: [browser_prepare]
"#,
    );
    let attached = no_state.prepare(7).await;
    assert_eq!(attached["status"], "ok", "{attached}");
    assert!(attached.get("target_id").is_none(), "{attached}");
    assert!(attached.get("tabs").is_none(), "{attached}");

    // Even if a target is already present for this runtime session, already-prepared
    // and repeat attach_existing must not emit target_id/tabs.
    let runtime_session = no_state.context.runtime_session_key(&no_state.session);
    assert_eq!(f.state(&runtime_session).await["status"], "ok");
    let already = no_state.call("browser_prepare", json!({"pid": PID})).await;
    assert_eq!(already["action"], "already_prepared", "{already}");
    assert!(already.get("target_id").is_none(), "{already}");
    assert!(already.get("tabs").is_none(), "{already}");
    let repeat = no_state.prepare(7).await;
    assert!(repeat.get("target_id").is_none(), "{repeat}");
    assert!(repeat.get("tabs").is_none(), "{repeat}");

    // 2. Manifest allows get_browser_state and existing_profile kind, without
    //    private_observation window/app scope.
    let no_obs = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    profiles:
      - kind: existing_profile
allow:
  tools: [browser_prepare, get_browser_state]
"#,
    );
    let attached = no_obs.prepare(7).await;
    assert_eq!(attached["status"], "ok", "{attached}");
    assert!(attached.get("target_id").is_none(), "{attached}");
    assert!(attached.get("tabs").is_none(), "{attached}");
    let runtime_session = no_obs.context.runtime_session_key(&no_obs.session);
    assert_eq!(f.state(&runtime_session).await["status"], "ok");
    let already = no_obs.call("browser_prepare", json!({"pid": PID})).await;
    assert_eq!(already["action"], "already_prepared", "{already}");
    assert!(already.get("target_id").is_none(), "{already}");
    assert!(already.get("tabs").is_none(), "{already}");

    // 3. Driver-owned isolated launch under a manifest also enforces
    //    private_observation (matching ToolRegistry).
    let iso_no_obs = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    profiles:
      - kind: isolated_new
allow:
  tools: [browser_prepare, get_browser_state]
"#,
    );
    let launched = iso_no_obs
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(
        launched["action"], "launched_isolated_browser",
        "{launched}"
    );
    assert!(launched.get("target_id").is_none(), "{launched}");
    assert!(launched.get("tabs").is_none(), "{launched}");
    let iso_pid = launched["prepared_pid"].as_i64().unwrap();
    let iso_already = iso_no_obs
        .call("browser_prepare", json!({"pid": iso_pid}))
        .await;
    assert_eq!(iso_already["action"], "already_prepared", "{iso_already}");
    assert!(iso_already.get("target_id").is_none(), "{iso_already}");
    assert!(iso_already.get("tabs").is_none(), "{iso_already}");
    crate::session::fire_session_end(&iso_no_obs.context.runtime_session_key(&iso_no_obs.session));

    // 4. When the manifest grants both get_browser_state and private_observation
    //    for the launched pid/window, the driver-owned isolated launch emits target/tabs.
    let next_pid = f.browser.lock().unwrap().pid + 1;
    let iso_with_obs = Bounded::with_manifest(
        &f,
        &format!(
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  desktop:
    windows: [{{pid: {next_pid}, window_id: 7}}]
  browser:
    profiles:
      - kind: isolated_new
allow:
  tools: [browser_prepare, get_browser_state]
"#
        ),
    );
    let launched = iso_with_obs
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(
        launched["action"], "launched_isolated_browser",
        "{launched}"
    );
    assert_eq!(launched["prepared_pid"], next_pid, "{launched}");
    assert!(launched["target_id"].as_str().is_some(), "{launched}");
    assert_eq!(
        launched["tabs"].as_array().map(Vec::len),
        Some(2),
        "{launched}"
    );
    crate::session::fire_session_end(
        &iso_with_obs
            .context
            .runtime_session_key(&iso_with_obs.session),
    );
}

#[tokio::test]
async fn manifest_profiles_gate_isolated_browser_prepare() {
    let f = fixture(CHROME, |_, _| {}).await;
    let named_work = session("work");
    let named_both = session("both");
    let named_only_profile = session("only");
    let root = PathBuf::from(std::env::var_os("CUA_DRIVER_BROWSER_PROFILE_ROOT").unwrap());

    // Manifest with only existing_profiles or existing_profile kind denies all isolated calls.
    for browser_yaml in [
        "    existing_profiles: [{pid: 41, window_id: 7}]",
        "    profiles:\n      - kind: existing_profile",
    ] {
        let bounded = Bounded::with_manifest(
            &f,
            &format!(
                r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
{browser_yaml}
allow:
  tools: [browser_prepare, get_browser_state, browser_cdp]
"#
            ),
        );
        for req in [
            json!({"allow_launch": true}),
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
            json!({"allow_launch": true, "profile": {"mode": "isolated_named", "name": named_work}}),
            json!({"pid": PID, "profile": {"mode": "isolated_new"}}),
        ] {
            let refused = bounded.call("browser_prepare", req.clone()).await;
            assert_eq!(
                refused["refusal"]["code"], "permission_denied",
                "{browser_yaml} / {req}: {refused}"
            );
        }
        assert_eq!(f.os.running.load(Ordering::SeqCst), 0);
    }

    // `isolated_new` permits isolated_new and denies isolated_named.
    let new_only = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    profiles:
      - kind: isolated_new
allow:
  tools: [browser_prepare, get_browser_state, browser_cdp]
"#,
    );
    let ok = new_only
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(ok["action"], "launched_isolated_browser", "{ok}");
    let denied = new_only
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_named", "name": named_work}}),
        )
        .await;
    assert_eq!(denied["refusal"]["code"], "permission_denied", "{denied}");
    crate::session::fire_session_end(&new_only.context.runtime_session_key(&new_only.session));
    assert_eq!(f.os.running.load(Ordering::SeqCst), 0);

    // `isolated_named` denies isolated_new and permits isolated_named.
    let named_only = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    profiles:
      - kind: isolated_named
allow:
  tools: [browser_prepare, get_browser_state, browser_cdp]
"#,
    );
    let denied = named_only
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(denied["refusal"]["code"], "permission_denied", "{denied}");
    let ok = named_only
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_named", "name": named_only_profile}}),
        )
        .await;
    assert_eq!(ok["action"], "launched_isolated_browser", "{ok}");
    crate::session::fire_session_end(&named_only.context.runtime_session_key(&named_only.session));
    assert_eq!(f.os.running.load(Ordering::SeqCst), 0);

    // `isolated` permits both isolated_new and isolated_named.
    let both = Bounded::with_manifest(
        &f,
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
    profiles:
      - kind: isolated
allow:
  tools: [browser_prepare, get_browser_state, browser_cdp]
"#,
    );
    let ok_new = both
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        )
        .await;
    assert_eq!(ok_new["action"], "launched_isolated_browser", "{ok_new}");
    let ok_named = both
        .call(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_named", "name": named_both}}),
        )
        .await;
    assert_eq!(
        ok_named["action"], "launched_isolated_browser",
        "{ok_named}"
    );
    crate::session::fire_session_end(&both.context.runtime_session_key(&both.session));
    assert_eq!(f.os.running.load(Ordering::SeqCst), 0);

    for name in [named_only_profile, named_both] {
        let dir = root.join(name);
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[tokio::test]
async fn manifest_allows_trusted_internal_view_on_approved_origin_but_blocks_caller_eval() {
    let f = fixture(CHROME, |_, _| {}).await;
    let bounded = Bounded::new(&f);
    let read = bounded.read().await;
    let target_id = read["target_id"].as_str().unwrap().to_owned();
    let tab_id = read["tab_id"].as_str().unwrap().to_owned();
    let view = super::view_params(Some("Save"));

    // 1. Caller-supplied Runtime.evaluate is rejected, even with exact view.js or forged flag.
    for params in [
        json!({"expression": "document.cookie", "returnByValue": true}),
        view.clone(),
    ] {
        let refused = bounded
            .call(
                "browser_cdp",
                json!({
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "method": "Runtime.evaluate",
                    "params": params,
                    "_internal_browser_view": true,
                }),
            )
            .await;
        assert_ne!(refused["status"], "ok", "caller eval must fail: {refused}");
    }
    assert_eq!(f.calls("Runtime.evaluate"), 0);

    // 2. Trusted internal view succeeds on the approved origin (https://a.test).
    let evidence = crate::tool::TrustedInvocationEvidence::default().with_internal_browser_view();
    let ok = data(
        &bounded
            .registry
            .invoke_with_context_and_evidence(
                "browser_cdp",
                json!({
                    "session": bounded.session,
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "method": "Runtime.evaluate",
                    "params": view.clone(),
                }),
                bounded.context.clone(),
                evidence.clone(),
            )
            .await,
    );
    assert_eq!(
        ok["status"], "ok",
        "trusted internal view should succeed: {ok}"
    );
    assert_eq!(f.calls("Runtime.evaluate"), 1);

    // 3. Trusted internal view still rejects arbitrary expressions.
    let bad_expr = data(
        &bounded
            .registry
            .invoke_with_context_and_evidence(
                "browser_cdp",
                json!({
                    "session": bounded.session,
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "method": "Runtime.evaluate",
                    "params": {"expression": "document.cookie", "returnByValue": true},
                }),
                bounded.context.clone(),
                evidence.clone(),
            )
            .await,
    );
    assert_ne!(bad_expr["status"], "ok", "{bad_expr}");
    assert_eq!(f.calls("Runtime.evaluate"), 1);

    // 4. Trusted internal view is still refused when the tab is on an unapproved origin.
    f.browser.lock().unwrap().url = "https://bank.test/".into();
    let wrong_origin = data(
        &bounded
            .registry
            .invoke_with_context_and_evidence(
                "browser_cdp",
                json!({
                    "session": bounded.session,
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "method": "Runtime.evaluate",
                    "params": view,
                }),
                bounded.context.clone(),
                evidence,
            )
            .await,
    );
    assert_eq!(
        wrong_origin["refusal"]["code"], "bounded_resource_outside_manifest",
        "{wrong_origin}"
    );
    assert_eq!(f.calls("Runtime.evaluate"), 1);
}

#[tokio::test]
async fn scoped_grant_allows_only_matching_browser_and_revoke_evicts_immediately() {
    use crate::authorization::{GrantScope, TestGrantRegistry};
    use std::collections::BTreeSet;

    let grants = TestGrantRegistry::new();
    let chrome = fixture(CHROME, |_, _| {}).await;
    let edge = fixture("Microsoft Edge com.microsoft.edgemac", |_, _| {}).await;

    let chrome_engine = BrowserEngine::new_with_grants(chrome.os.clone(), None, grants.clone());
    let edge_engine = BrowserEngine::new_with_grants(edge.os.clone(), None, grants.clone());

    let chrome_set = BTreeSet::from([BrowserProduct::GoogleChrome]);
    grants
        .grant_live(
            "existing-profile",
            GrantScope::Products(chrome_set.clone()),
            None,
        )
        .unwrap();

    // Edge is refused by both browser_prepare and get_browser_state (not_attached).
    let edge_run = session("edge");
    let edge_refused = data(
        &BrowserTool::new(Kind::Prepare, edge_engine.clone())
            .invoke(json!({
                "pid": PID,
                "window_id": 7,
                "session": edge_run,
                "strategy": {"kind": "existing_profile"}
            }))
            .await,
    );
    assert_eq!(
        edge_refused["refusal"]["detail"]["reason"], "launch_grant_required",
        "{edge_refused}"
    );
    assert!(
        edge_refused["refusal"]["message"]
            .as_str()
            .is_some_and(
                |m| m.contains("cua-driver grant existing-profile --browser edge")
                    && m.contains("--grant existing-profile")
            ),
        "{edge_refused}"
    );
    let edge_not_attached = data(
        &BrowserTool::new(Kind::State, edge_engine)
            .invoke(json!({"pid": PID, "window_id": 7, "session": edge_run}))
            .await,
    );
    assert_eq!(
        edge_not_attached["refusal"]["detail"]["reason"], "launch_grant_required",
        "{edge_not_attached}"
    );
    assert!(edge_not_attached["refusal"]["detail"]
        .get("next_call")
        .is_none());
    assert_eq!(edge.server.accepted_connections(), 0);

    // Chrome attaches and binds cleanly.
    let chrome_run = session("chrome");
    let prepared = data(
        &BrowserTool::new(Kind::Prepare, chrome_engine.clone())
            .invoke(json!({
                "pid": PID,
                "window_id": 7,
                "session": chrome_run,
                "strategy": {"kind": "existing_profile"}
            }))
            .await,
    );
    assert_eq!(prepared["status"], "ok", "{prepared}");
    let state = data(
        &BrowserTool::new(Kind::State, chrome_engine.clone())
            .invoke(json!({"pid": PID, "window_id": 7, "session": chrome_run}))
            .await,
    );
    assert_eq!(state["status"], "ok", "{state}");
    let target_id = state["target_id"].as_str().unwrap().to_owned();
    let tab_id = state["tabs"][0]["tab_id"].as_str().unwrap().to_owned();
    assert_eq!(chrome.server.active_connections(), 1);

    // A separate DriverOwned isolated browser on the same engine stays alive on revoke.
    let iso_run = session("iso");
    let iso = data(
        &BrowserTool::new(Kind::Prepare, chrome_engine.clone())
            .invoke(json!({
                "session": iso_run,
                "allow_launch": true,
                "profile": {"mode": "isolated_new"}
            }))
            .await,
    );
    assert_eq!(iso["action"], "launched_isolated_browser", "{iso}");
    let iso_pid = iso["prepared_pid"].as_i64().unwrap();
    let iso_state = data(
        &BrowserTool::new(Kind::State, chrome_engine.clone())
            .invoke(json!({"pid": iso_pid, "window_id": 7, "session": iso_run}))
            .await,
    );
    assert_eq!(iso_state["status"], "ok", "{iso_state}");
    assert_eq!(chrome.os.running.load(Ordering::SeqCst), 1);

    // Revoking a different browser (brave) leaves Chrome attached.
    let brave_set = BTreeSet::from([BrowserProduct::Brave]);
    assert_eq!(
        grants.revoke("existing-profile", Some(&brave_set)).unwrap(),
        0
    );
    let ok_cdp = data(
        &BrowserTool::new(Kind::Cdp, chrome_engine.clone())
            .invoke(json!({
                "session": chrome_run,
                "target_id": target_id,
                "tab_id": tab_id,
                "method": "Runtime.evaluate",
                "params": {"expression": "1+1", "returnByValue": true}
            }))
            .await,
    );
    assert_eq!(ok_cdp["status"], "ok", "{ok_cdp}");

    // Revoking Chrome immediately evicts the existing-profile session & closes its WS.
    assert_eq!(
        grants
            .revoke("existing-profile", Some(&chrome_set))
            .unwrap(),
        1
    );
    let stale = data(
        &BrowserTool::new(Kind::Cdp, chrome_engine.clone())
            .invoke(json!({
                "session": chrome_run,
                "target_id": target_id,
                "tab_id": tab_id,
                "method": "Runtime.evaluate",
                "params": {"expression": "1+1", "returnByValue": true}
            }))
            .await,
    );
    assert_eq!(stale["refusal"]["code"], "browser_binding_stale", "{stale}");
    let rebind = data(
        &BrowserTool::new(Kind::State, chrome_engine.clone())
            .invoke(json!({"pid": PID, "window_id": 7, "session": chrome_run}))
            .await,
    );
    assert_eq!(
        rebind["refusal"]["detail"]["reason"],
        "launch_grant_required"
    );

    // Note: the isolated browser reused the mock URL (shared connection), so end it now
    // after verifying it stayed alive through the revoke.
    assert_eq!(chrome.os.running.load(Ordering::SeqCst), 1);
    let iso_cdp = data(
        &BrowserTool::new(Kind::Cdp, chrome_engine.clone())
            .invoke(json!({
                "session": iso_run,
                "target_id": iso_state["target_id"],
                "tab_id": iso_state["tabs"][0]["tab_id"],
                "method": "Runtime.evaluate",
                "params": {"expression": "2+2", "returnByValue": true}
            }))
            .await,
    );
    assert_eq!(iso_cdp["status"], "ok", "{iso_cdp}");
    crate::session::fire_session_end(&iso_run);
    for _ in 0..40 {
        if chrome.server.active_connections() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(chrome.server.active_connections(), 0);
}

#[tokio::test]
async fn revoke_closes_grant_websocket_without_touching_approval_host_or_ttl_expires_lazily() {
    use crate::authorization::{GrantScope, TestGrantRegistry};

    let grants = TestGrantRegistry::new();
    let f = fixture(CHROME, |_, _| {}).await;
    let host_engine =
        BrowserEngine::new_with_grants(f.os.clone(), Some(f.host.clone()), grants.clone());

    // 1. Attach via ApprovalHost while no grant is active.
    let host_run = session("host");
    let host_prep = data(
        &BrowserTool::new(Kind::Prepare, host_engine.clone())
            .invoke(json!({
                "pid": PID,
                "window_id": 7,
                "session": host_run,
                "strategy": {"kind": "existing_profile"}
            }))
            .await,
    );
    assert_eq!(host_prep["status"], "ok", "{host_prep}");
    let host_state = data(
        &BrowserTool::new(Kind::State, host_engine.clone())
            .invoke(json!({"pid": PID, "window_id": 7, "session": host_run}))
            .await,
    );
    let host_target = host_state["target_id"].as_str().unwrap().to_owned();
    let host_tab = host_state["tabs"][0]["tab_id"].as_str().unwrap().to_owned();
    assert!(f.host.asked.load(Ordering::SeqCst));

    // 2. Grant live `all` on a separate grant-only engine (distinct mock server so WS count is isolated).
    let g = fixture(CHROME, |_, _| {}).await;
    let grant_engine = BrowserEngine::new_with_grants(g.os.clone(), None, grants.clone());
    grants
        .grant_live("existing-profile", GrantScope::All, None)
        .unwrap();
    let grant_run = session("grant");
    assert_eq!(
        data(
            &BrowserTool::new(Kind::Prepare, grant_engine.clone())
                .invoke(json!({
                    "pid": PID,
                    "window_id": 7,
                    "session": grant_run,
                    "strategy": {"kind": "existing_profile"}
                }))
                .await,
        )["status"],
        "ok"
    );
    assert_eq!(g.server.active_connections(), 1);

    // 3. Revoke `all`: grant-backed WS closes immediately, ApprovalHost target still works.
    assert_eq!(grants.revoke("existing-profile", None).unwrap(), 1);
    for _ in 0..40 {
        if g.server.active_connections() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        g.server.active_connections(),
        0,
        "revoking grant must close its WebSocket immediately"
    );
    let host_cdp = data(
        &BrowserTool::new(Kind::Cdp, host_engine)
            .invoke(json!({
                "session": host_run,
                "target_id": host_target,
                "tab_id": host_tab,
                "method": "Runtime.evaluate",
                "params": {"expression": "1", "returnByValue": true}
            }))
            .await,
    );
    assert_eq!(
        host_cdp["status"], "ok",
        "ApprovalHost route must survive grant revoke: {host_cdp}"
    );

    // 4. Short-lived grant expires lazily on window() and connected() without calling revoke.
    let exp_run = session("exp");
    let expiry = std::time::Instant::now() + std::time::Duration::from_millis(500);
    grants.insert_with_expiry("existing_profile", GrantScope::All, Some(expiry));
    assert_eq!(
        data(
            &BrowserTool::new(Kind::Prepare, grant_engine.clone())
                .invoke(json!({
                    "pid": PID,
                    "window_id": 7,
                    "session": exp_run,
                    "strategy": {"kind": "existing_profile"}
                }))
                .await,
        )["status"],
        "ok"
    );
    let exp_state = data(
        &BrowserTool::new(Kind::State, grant_engine.clone())
            .invoke(json!({"pid": PID, "window_id": 7, "session": exp_run}))
            .await,
    );
    assert_eq!(exp_state["status"], "ok", "{exp_state}");
    tokio::time::sleep_until(tokio::time::Instant::from_std(
        expiry + std::time::Duration::from_millis(30),
    ))
    .await;
    let expired_cdp = data(
        &BrowserTool::new(Kind::Cdp, grant_engine.clone())
            .invoke(json!({
                "session": exp_run,
                "target_id": exp_state["target_id"],
                "tab_id": exp_state["tabs"][0]["tab_id"],
                "method": "Runtime.evaluate",
                "params": {"expression": "1", "returnByValue": true}
            }))
            .await,
    );
    assert_eq!(
        expired_cdp["refusal"]["code"], "browser_binding_stale",
        "{expired_cdp}"
    );
    let expired_prepare = data(
        &BrowserTool::new(Kind::Prepare, grant_engine)
            .invoke(json!({
                "pid": PID,
                "window_id": 7,
                "session": exp_run,
                "strategy": {"kind": "existing_profile"}
            }))
            .await,
    );
    assert_eq!(
        expired_prepare["refusal"]["detail"]["reason"], "launch_grant_required",
        "{expired_prepare}"
    );
    for _ in 0..40 {
        if g.server.active_connections() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(g.server.active_connections(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_existing_post_connect_revocation_rejects_route_and_closes_socket() {
    use super::cdp::CdpConnection;
    use super::session::{
        BrowserRefusalCode, Caller, EndpointAccessClass, ExistingProfileAuthSource,
    };
    use crate::authorization::{GrantScope, TestGrantRegistry};
    use futures_util::StreamExt;
    use std::sync::Barrier;

    // 1. Direct try_add guard rejects a revoked grant and drops/closes the WebSocket.
    let grants = TestGrantRegistry::new();
    let f = fixture(CHROME, |_, _| {}).await;
    let engine = BrowserEngine::new_with_grants(f.os.clone(), None, grants.clone());
    let run = session("toctou-direct");
    let caller = Caller {
        session: run.clone(),
        transport: None,
    };
    grants
        .grant_live("existing-profile", GrantScope::All, None)
        .unwrap();
    let conn = Arc::new(CdpConnection::connect(&f.server.ws_url()).await.unwrap());
    for _ in 0..40 {
        if f.server.active_connections() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(f.server.active_connections(), 1);
    assert_eq!(grants.revoke("existing-profile", None).unwrap(), 1);
    let err = engine
        .try_add(
            &caller,
            PID,
            EndpointAccessClass::ExistingProfileApproved,
            Some(BrowserProduct::GoogleChrome),
            ExistingProfileAuthSource::LaunchGrant,
            f.server.ws_url(),
            conn,
        )
        .expect_err("revoked grant must be rejected when inserting session");
    assert_eq!(err.code, BrowserRefusalCode::BrowserConsentRevoked);
    for _ in 0..40 {
        if f.server.active_connections() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        f.server.active_connections(),
        0,
        "rejected connection must be dropped and closed"
    );
    let not_attached = data(
        &BrowserTool::new(Kind::State, engine.clone())
            .invoke(json!({"pid": PID, "window_id": 7, "session": run}))
            .await,
    );
    assert_eq!(
        not_attached["refusal"]["detail"]["reason"],
        "launch_grant_required"
    );

    // 2. Concurrent try_add vs revoke never deadlocks and never leaves a surviving session.
    for round in 0..25 {
        grants
            .grant_live("existing-profile", GrantScope::All, None)
            .unwrap();
        let conn = Arc::new(CdpConnection::connect(&f.server.ws_url()).await.unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        let e1 = engine.clone();
        let g2 = grants.clone();
        let url = f.server.ws_url();
        let round_session = format!("toctou-race-{round}");
        let round_caller = Caller {
            session: round_session.clone(),
            transport: None,
        };
        let add_task = tokio::task::spawn_blocking(move || {
            b1.wait();
            e1.try_add(
                &round_caller,
                PID,
                EndpointAccessClass::ExistingProfileApproved,
                Some(BrowserProduct::GoogleChrome),
                ExistingProfileAuthSource::LaunchGrant,
                url,
                conn,
            )
        });
        let revoke_task = tokio::task::spawn_blocking(move || {
            b2.wait();
            g2.revoke("existing-profile", None).unwrap()
        });
        let (add_res, revoke_res) = tokio::join!(add_task, revoke_task);
        assert_eq!(revoke_res.unwrap(), 1);
        if let Err(refusal) = add_res.unwrap() {
            assert_eq!(refusal.code, BrowserRefusalCode::BrowserConsentRevoked);
        }
        let state = data(
            &BrowserTool::new(Kind::State, engine.clone())
                .invoke(json!({"pid": PID, "window_id": 7, "session": round_session}))
                .await,
        );
        assert_eq!(
            state["refusal"]["detail"]["reason"], "launch_grant_required",
            "round {round} left a surviving session: {state}"
        );
    }
    for _ in 0..40 {
        if f.server.active_connections() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(f.server.active_connections(), 0);

    // 3. End-to-end attach_existing: revoke during WebSocket handshake before connect returns.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{addr}/devtools/browser/race");
    let grants_handshake = TestGrantRegistry::new();
    grants_handshake
        .grant_live("existing-profile", GrantScope::All, None)
        .unwrap();
    let revoke_on_accept = grants_handshake.clone();
    let closed = Arc::new(tokio::sync::Notify::new());
    let closed_srv = closed.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // Revoke after authorize_existing passed and while attach_existing is dialing.
        assert_eq!(
            revoke_on_accept.revoke("existing-profile", None).unwrap(),
            1
        );
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(_)) = ws.next().await {}
        closed_srv.notify_one();
    });

    let f_e2e = fixture(CHROME, |os, _| {
        os.ports = vec![addr.port()];
        os.url = ws_url.clone();
        write_active_port(os.profile.path(), &ws_url);
    })
    .await;
    let e2e_engine =
        BrowserEngine::new_with_grants(f_e2e.os.clone(), None, grants_handshake.clone());
    let e2e_run = session("toctou-e2e");
    let prepared = data(
        &BrowserTool::new(Kind::Prepare, e2e_engine.clone())
            .invoke(json!({
                "pid": PID,
                "window_id": 7,
                "session": e2e_run,
                "strategy": {"kind": "existing_profile"}
            }))
            .await,
    );
    assert_eq!(
        prepared["refusal"]["code"], "browser_consent_revoked",
        "{prepared}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), closed.notified())
        .await
        .expect("rejected attach_existing connection must close cleanly");
    server_task.await.unwrap();
    let after = data(
        &BrowserTool::new(Kind::State, e2e_engine)
            .invoke(json!({"pid": PID, "window_id": 7, "session": e2e_run}))
            .await,
    );
    assert_eq!(
        after["refusal"]["detail"]["reason"],
        "launch_grant_required"
    );
}

#[tokio::test]
async fn standard_mode_manifest_with_active_grant_refuses_out_of_manifest_window() {
    use crate::authorization::{GrantScope, PermissionMode, TestGrantRegistry};
    use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
    use std::time::Duration;

    let f = fixture(CHROME, |os, _| {
        os.windows.lock().unwrap().push(NativeWindow {
            id: 8,
            title: "Other - Browser".into(),
            bounds: AT,
        });
    })
    .await;
    let grants = TestGrantRegistry::new();
    grants
        .grant_live("existing-profile", GrantScope::All, None)
        .unwrap();
    let engine = BrowserEngine::new_with_grants(f.os.clone(), None, grants);

    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(
        file.path(),
        r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  desktop:
    windows: [{pid: 41, window_id: 7}, {pid: 41, window_id: 8}]
  browser:
    existing_profiles: [{pid: 41, window_id: 7}]
allow:
  tools: [get_browser_state, browser_prepare]
"#,
    )
    .unwrap();
    let manifest = crate::session_manifest::load_manifest(file.path()).unwrap();
    let (hour, idle) = (Duration::from_secs(3600), Duration::from_secs(300));
    let ceiling =
        SessionModeCeiling::for_trusted_sessions([PermissionMode::Standard], false, hour, idle)
            .unwrap();
    let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(PermissionMode::Standard, Some(Arc::new(manifest)))
        .unwrap();

    let mut registry = crate::tool::ToolRegistry::new();
    super::tools::register_browser_tools(&engine, &mut registry);
    let run = session("std-manifest");

    // Out-of-manifest window 8 must not receive detail.next_call: browser_prepare even
    // when an active Standard-mode live grant covers existing_profile.
    let refused_state = data(
        &registry
            .invoke_with_context(
                "get_browser_state",
                json!({"pid": PID, "window_id": 8, "session": run}),
                context.clone(),
            )
            .await,
    );
    let detail = &refused_state["refusal"]["detail"];
    assert_eq!(
        refused_state["refusal"]["code"], "browser_consent_required",
        "{refused_state}"
    );
    assert_eq!(
        detail["reason"], "existing_profile_not_authorized",
        "{refused_state}"
    );
    assert!(detail.get("next_call").is_none(), "{detail}");

    let refused_prepare = data(
        &registry
            .invoke_with_context(
                "browser_prepare",
                json!({
                    "pid": PID,
                    "window_id": 8,
                    "session": run,
                    "strategy": {"kind": "existing_profile"}
                }),
                context.clone(),
            )
            .await,
    );
    assert_ne!(refused_prepare["status"], "ok", "{refused_prepare}");
    assert_eq!(f.server.accepted_connections(), 0);

    // In-manifest window 7 still gets detail.next_call because both manifest and grant allow it.
    let allowed_state = data(
        &registry
            .invoke_with_context(
                "get_browser_state",
                json!({"pid": PID, "window_id": 7, "session": run}),
                context,
            )
            .await,
    );
    assert_eq!(
        allowed_state["refusal"]["detail"]["next_call"]["tool"], "browser_prepare",
        "{allowed_state}"
    );
    assert_eq!(
        allowed_state["refusal"]["detail"]["next_call"]["arguments"]["window_id"],
        7
    );
    assert_eq!(f.server.accepted_connections(), 0);
}
