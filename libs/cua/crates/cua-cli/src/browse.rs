//! One-step web browsing in a sandbox: `cua sb create --browser` and the MCP
//! `sandbox_create {"browser": true}` preset.
//!
//! The browser runs INSIDE the sandbox and is driven by the sandbox's own
//! cua-driver embedded in cua-spacesd. This module chains the browser
//! setup calls every agent would otherwise make one by one: wait for the
//! desktop, launch a driver-owned throwaway Chromium profile, find its
//! window, bind it, and optionally open a first URL. All input stays with
//! cua-driver; nothing here touches the host's browsers or profiles.

use crate::{computer::Computer, sandbox};
use cua_sdk::{Cua, CuaError, SpacesdClient};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The driver session label the preset uses when the caller names none.
pub const DEFAULT_SESSION: &str = "browse";

/// Upper bound on one driver call during setup.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the desktop (display, window manager, cua-driver) may take.
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(180);
/// Polls for the launched browser's first window (bounded).
const WINDOW_POLLS: u32 = 60;
const WINDOW_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Calls one cua-driver tool on the sandbox's spacesd and returns its
/// structured result (or its text, parsed as JSON when it is JSON). A
/// tool-level failure is an error carrying the tool's own message.
pub async fn driver_call(env: &SpacesdClient, tool: &str, args: Value) -> Result<Value, CuaError> {
    use cua_spacesd_client::pb;
    let resp = env
        .inner()
        .driver()
        .call_tool(pb::CallToolRequest {
            name: tool.into(),
            arguments_json: args.to_string(),
            timeout: Some(pbjson_types::Duration {
                seconds: CALL_TIMEOUT.as_secs() as i64,
                nanos: 0,
            }),
        })
        .await
        .map_err(|s| CuaError::Env(format!("{tool}: {}", s.message())))?
        .into_inner();
    let text: Vec<String> = resp
        .content
        .iter()
        .filter_map(|c| match &c.content {
            Some(pb::tool_content::Content::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect();
    let structured = (!resp.structured_json.trim().is_empty())
        .then(|| serde_json::from_str::<Value>(&resp.structured_json).ok())
        .flatten();
    if resp.is_error
        || structured
            .as_ref()
            .is_some_and(|v| v["status"] == "refused")
    {
        let detail = structured
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_else(|| text.join("\n"));
        return Err(CuaError::Env(format!("{tool} failed: {detail}")));
    }
    Ok(structured.unwrap_or_else(|| {
        let joined = text.join("\n");
        serde_json::from_str(&joined).unwrap_or_else(|_| json!({ "text": joined }))
    }))
}

/// The first window `pid` owns, from a `list_windows` result.
fn window_of(list: &Value, pid: i64) -> Option<i64> {
    list["windows"]
        .as_array()?
        .iter()
        .filter(|w| w["pid"].as_i64() == Some(pid))
        .find_map(|w| window_id(&w["window_id"]))
}

/// cua-driver sends a window id above 2^53 - 1 as its decimal string so
/// JSON-double clients keep it exact (#5617); smaller ids are integers.
fn window_id(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The active tab of a bind result (else its first tab).
fn tab_of(bind: &Value) -> Option<String> {
    let tabs = bind["tabs"].as_array()?;
    tabs.iter()
        .find(|t| t["active"].as_bool() == Some(true))
        .or_else(|| tabs.first())
        .and_then(|t| t["tab_id"].as_str())
        .map(str::to_string)
}

/// A runnable call for the exact tab and examples for subsequent commands.
fn next_steps(space: &str, session: &str, target: &str, tab: &str) -> Value {
    json!({
        "call_tool": {
            "space": space,
            "tool": "browser_cdp",
            "arguments": {
                "session": session, "target_id": target, "tab_id": tab,
                "method": "Runtime.evaluate",
                "params": {"expression": "document.body.innerText", "returnByValue": true},
            },
        },
        "commands": [
            {"method": "Page.navigate", "params": {"url": "https://example.com"}},
            {"method": "Runtime.evaluate", "params": {"expression": "document.querySelector('input')?.focus()"}},
            {"method": "Input.insertText", "params": {"text": "hello"}, "delivery_mode": "foreground"},
            {"method": "Input.dispatchMouseEvent", "params": {"type": "mouseWheel", "x": 100, "y": 100, "deltaX": 0, "deltaY": 600}, "delivery_mode": "foreground"},
            {"method": "Page.captureScreenshot", "params": {"format": "png"}},
        ],
        "note": "Keep the tab IDs and replace method and params for each browser_cdp call. Read result.result.value after Runtime.evaluate. Verify the page after changes. Use foreground delivery only in this dedicated sandbox. With packed driver MCP, use browser steps instead. Delete the sandbox when done (sandbox_delete).",
    })
}

/// Launches a driver-owned Chromium with a fresh throwaway profile in the
/// sandbox `sb`, binds it, and navigates to `url` when given. Returns the
/// ids every later browser tool call needs.
pub async fn start(
    cua: &Arc<Cua>,
    sb: &str,
    url: Option<&str>,
    session: &str,
) -> Result<Value, CuaError> {
    let env = sandbox::env_of(cua, sb).await?;
    Computer::new(env.clone())
        .ensure_desktop(DESKTOP_TIMEOUT)
        .await?;
    let prepared = driver_call(
        &env,
        "browser_prepare",
        json!({
            "session": session,
            "allow_launch": true,
            "profile": {"mode": "isolated_new"},
        }),
    )
    .await?;
    let pid = prepared["prepared_pid"].as_i64().ok_or_else(|| {
        CuaError::Env(format!(
            "browser_prepare launched no browser (does the image ship Chromium? see `cua images ls --browser`): {prepared}"
        ))
    })?;
    let mut window = None;
    for _ in 0..WINDOW_POLLS {
        let list = driver_call(&env, "list_windows", json!({"pid": pid})).await?;
        window = window_of(&list, pid);
        if window.is_some() {
            break;
        }
        tokio::time::sleep(WINDOW_POLL_INTERVAL).await;
    }
    let window = window.ok_or_else(|| {
        CuaError::Timeout(format!(
            "the browser (pid {pid}) opened no window within {}s",
            WINDOW_POLLS as u64 * WINDOW_POLL_INTERVAL.as_millis() as u64 / 1000
        ))
    })?;
    let bind = driver_call(
        &env,
        "get_browser_state",
        json!({"session": session, "pid": pid, "window_id": window}),
    )
    .await?;
    if bind["status"] != "ok" || bind["mutation_allowed"] != true {
        return Err(CuaError::Env(format!(
            "the browser window could not be bound exactly: {bind}"
        )));
    }
    let target = bind["target_id"]
        .as_str()
        .ok_or_else(|| CuaError::Env(format!("bind returned no target_id: {bind}")))?
        .to_string();
    let tab =
        tab_of(&bind).ok_or_else(|| CuaError::Env(format!("bind returned no tab: {bind}")))?;
    let mut page_url = "about:blank".to_owned();
    if let Some(url) = url.filter(|u| !u.is_empty()) {
        driver_call(
            &env,
            "browser_cdp",
            json!({"session": session, "target_id": target, "tab_id": tab,
                   "method": "Page.navigate", "params": {"url": url}}),
        )
        .await?;
        // Page.navigate reports a frame id. Read the committed URL after redirects.
        let page = driver_call(
            &env,
            "browser_cdp",
            json!({"session": session, "target_id": target, "tab_id": tab,
                   "method": "Page.getFrameTree"}),
        )
        .await?;
        page_url = page
            .pointer("/result/frameTree/frame/url")
            .and_then(Value::as_str)
            .ok_or_else(|| CuaError::Env("the browser returned no page URL".into()))?
            .to_owned();
    }
    Ok(json!({
        "space": sb,
        "session": session,
        "browser": {
            "product": "chromium",
            "profile": "driver-owned throwaway profile (deleted with the sandbox)",
            "pid": pid,
            "window_id": window,
            "target_id": target,
            "tab_id": tab,
        },
        "url": page_url,
        "next": next_steps(sb, session, &target, &tab),
    }))
}

/// Registers the sandbox `sb` as a Space (so `call_tool`, `list_tools` and
/// the other Spaces tools accept it) unless it already is one.
pub async fn register_space(cua: &Arc<Cua>, sb: &str) -> Result<(), CuaError> {
    let spaces = cua.spaces();
    // SDK resolve verifies a cached/registered record without refreshing the
    // unrelated relay directory. Runtime resolve alone only parses some IDs.
    match spaces.resolve(sb.into()).await {
        Ok(_) => return Ok(()),
        Err(CuaError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    let r = spaces
        .call_tool_json("add_space".into(), Some(json!({"url": sb}).to_string()))
        .await?;
    if r.is_error {
        return Err(CuaError::Env(format!(
            "could not register {sb} as a Space: {}",
            r.content_json
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registration_uses_records_during_relay_failure() {
        for daemon in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let relay = cua_host::testing::FakeRelay::start().await;
            let target = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
            let runtime = cua_daemon::Runtime::new(cua_daemon::RuntimeConfig {
                spaces_home: Some(home.path().join("spaces")),
                state_dir: Some(home.path().join("sandboxes")),
                ..Default::default()
            })
            .unwrap();
            runtime
                .spaces()
                .set_relay(Some(cua_spaces::RelayAccount::new(
                    &relay.url,
                    Arc::new(cua_host::StaticToken("invalid-token".into())),
                )));
            let server = if daemon {
                Some(
                    cua_daemon::server::start(
                        runtime.clone(),
                        cua_daemon::server::ServerConfig {
                            socket_path: None,
                            loopback: Some("127.0.0.1:0".parse().unwrap()),
                            token: "fixture".into(),
                            discovery_path: Some(home.path().join("daemon.json")),
                            bridge_ticket_ttl: Duration::from_secs(30),
                        },
                    )
                    .await
                    .unwrap(),
                )
            } else {
                None
            };
            let cua = match &server {
                Some(server) => {
                    Cua::connect(server.loopback_url.clone(), Some(server.token.clone())).unwrap()
                }
                None => Cua::from_runtime(runtime.clone()),
            };
            assert!(cua.spaces().list().await.is_err());
            // Canonical syntax is not evidence of registration.
            let id = format!("direct:{}", target.addr);
            assert!(matches!(
                cua.spaces().resolve(id.clone()).await,
                Err(CuaError::NotFound(_))
            ));
            register_space(&cua, &id).await.unwrap();
            assert_eq!(runtime.spaces().registry().list().unwrap().len(), 1);
            assert_eq!(cua.spaces().resolve(id.clone()).await.unwrap().id, id);
            // Existing records must not be re-added (and lose their metadata).
            let path = home.path().join("spaces/spaces.json");
            let before = std::fs::read(&path).unwrap();
            target
                .state
                .refuse_capabilities
                .store(true, std::sync::atomic::Ordering::SeqCst);
            register_space(&cua, &id).await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), before);
            // A corrupt registry is an error, not proof of absence.
            std::fs::write(&path, b"not json").unwrap();
            let error = register_space(&cua, &id).await.unwrap_err();
            assert!(!matches!(error, CuaError::NotFound(_)));
            assert_eq!(std::fs::read(&path).unwrap(), b"not json");
            if let Some(server) = server {
                server.shutdown();
            }
        }
    }

    #[test]
    fn picks_the_launched_window_and_the_active_tab() {
        let list = json!({"windows": [
            {"pid": 7, "window_id": 1},
            {"pid": 365, "window_id": 39845892},
            {"pid": 365, "window_id": 2},
        ]});
        assert_eq!(window_of(&list, 365), Some(39845892));
        assert_eq!(window_of(&list, 9), None);
        let large = json!({"windows": [{"pid": 365, "window_id": "8150598731930175945"}]});
        assert_eq!(window_of(&large, 365), Some(8_150_598_731_930_175_945));
        let bind = json!({"tabs": [
            {"tab_id": "a", "active": false},
            {"tab_id": "b", "active": true},
        ]});
        assert_eq!(tab_of(&bind).as_deref(), Some("b"));
        assert_eq!(
            tab_of(&json!({"tabs": [{"tab_id": "x"}]})).as_deref(),
            Some("x")
        );
        assert_eq!(tab_of(&json!({})), None);
    }

    #[test]
    fn next_steps_name_the_ids_once() {
        let n = next_steps("local:b", "s", "bt-1", "tab-1");
        let call = &n["call_tool"];
        assert_eq!(call["space"], "local:b");
        assert_eq!(call["arguments"]["session"], "s");
        assert_eq!(call["arguments"]["target_id"], "bt-1");
        assert_eq!(call["arguments"]["tab_id"], "tab-1");
        assert_eq!(call["tool"], "browser_cdp");
        assert_eq!(call["arguments"]["method"], "Runtime.evaluate");
        for method in [
            "Page.navigate",
            "Input.insertText",
            "Input.dispatchMouseEvent",
            "Page.captureScreenshot",
        ] {
            assert!(
                n["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|command| command["method"] == method && command["params"].is_object()),
                "{method}"
            );
        }
    }
}
