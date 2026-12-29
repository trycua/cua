// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Filling a saved login into a Space's browser through its cua-driver.
//!
//! The broker authorizes the login. Use the caller's bound tab or open a
//! driver-owned Chromium profile. Check the top frame's origin before sending
//! any credentials. A CDP object handle pins the subsequent function call to
//! the same document, where the origin is checked again before writing.
//!
//! Credentials travel in one call, sealed to the Space's own key
//! (`cua-machine-seal`) and to the guest that holds it, whatever carries the
//! connection; the answer comes back sealed too. A Space that cannot open a
//! sealed call is refused before anything happens in it, and nothing can ask
//! for less: there is no unsealed way to send them. Never forward page
//! content, exception text or transport diagnostics to the caller or the
//! audit log.

use std::sync::Arc;
use std::time::Duration;

use cua_keyvault::broker::{BrowserRef, LoginFill, LoginFilled, origin_of};
use cua_keyvault::{Error as KvError, Result as KvResult};
use cua_machine_seal::{
    Error as SealError, MachinePublicKey, PinStore, SEALED_CALL_FEATURE, is_guest_id, purpose,
};
use cua_spacesd_client::{SpacesdClient, pb};
use serde_json::{Value, json};
use zeroize::Zeroizing;

/// One cua-driver call's result, reduced to what the fill reads.
#[derive(Default)]
pub struct DriverReply {
    /// The tool reported a failure (a refusal is one).
    pub is_error: bool,
    /// `structuredContent`.
    pub structured: Value,
}

/// The Space's cua-driver, as the fill uses it.
#[async_trait::async_trait]
pub trait Driver: Send + Sync {
    /// Calls one driver tool.
    async fn call(&self, tool: &str, args: Value) -> KvResult<DriverReply>;
    /// Waits between polls (a test driver returns at once).
    async fn pause(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
    /// Who the credentials are sealed to. An error when this Space cannot
    /// open a sealed call, or is not the one its key was pinned for.
    async fn recipient(&self) -> KvResult<Recipient>;
    /// Calls one driver tool with a sealed envelope, the only way
    /// credentials reach a Space. Returns the answer, still sealed.
    async fn call_sealed(&self, envelope: Vec<u8>) -> KvResult<Vec<u8>>;
}

/// The one Space a login is sealed to.
#[derive(Clone, Debug)]
pub struct Recipient {
    /// The guest that holds the key: it opens only what names it.
    pub guest_id: String,
    /// The Space's own key.
    pub key: MachinePublicKey,
}

/// What `CallSealedToolResponse.sealed_result` holds.
#[derive(serde::Deserialize)]
struct SealedResult {
    is_error: bool,
    structured: Value,
}

/// How long one driver call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);

/// A connected Space's cua-driver. Always the one its cua-spacesd serves: a
/// service the Space declares under the same name never gets a login.
pub struct SpaceDriver<'a> {
    /// The connected Space.
    pub space: &'a cua_spaces::Space,
    /// What the Space's key is pinned under. It stays the same until the
    /// user removes the Space, whatever a relay lists meanwhile.
    pub pin: String,
    /// The key and guest id each Space had at its first sign-in.
    pub pins: Arc<PinStore>,
}

impl SpaceDriver<'_> {
    fn env(&self) -> KvResult<&SpacesdClient> {
        self.space.spacesd().map_err(|_| cannot_seal())
    }
}

fn wire_timeout() -> Option<pbjson_types::Duration> {
    Some(pbjson_types::Duration {
        seconds: CALL_TIMEOUT.as_secs() as i64,
        nanos: 0,
    })
}

fn reply(is_error: bool, structured_json: &str) -> DriverReply {
    DriverReply {
        is_error,
        structured: serde_json::from_str(structured_json).unwrap_or(Value::Null),
    }
}

#[async_trait::async_trait]
impl Driver for SpaceDriver<'_> {
    async fn call(&self, tool: &str, args: Value) -> KvResult<DriverReply> {
        let r = self
            .env()?
            .driver()
            .call_tool(pb::CallToolRequest {
                name: tool.into(),
                arguments_json: args.to_string(),
                timeout: wire_timeout(),
            })
            .await
            .map_err(|_| driver_error(tool))?
            .into_inner();
        Ok(reply(r.is_error, &r.structured_json))
    }

    async fn recipient(&self) -> KvResult<Recipient> {
        // Asked again for every sign-in: a cached answer can name the key of
        // the machine this one replaced.
        let caps = self
            .env()?
            .refresh_capabilities()
            .await
            .map_err(|_| KvError::Backend("the Space did not report its sealing key".into()))?;
        let key = <[u8; 32]>::try_from(caps.machine_seal_public_key.as_slice())
            .ok()
            .filter(|_| {
                caps.features
                    .iter()
                    .any(|f| f.name == SEALED_CALL_FEATURE && f.supported)
            })
            .ok_or_else(cannot_seal)?;
        let guest_id = caps.machine_seal_guest_id;
        if !is_guest_id(&guest_id) {
            return Err(cannot_seal());
        }
        let key = MachinePublicKey::from_bytes(key)
            .map_err(|e| KvError::Forbidden(format!("this Space's sealing key: {e}")))?;
        self.pins
            .pin_guest(&self.pin, key, &guest_id)
            .map_err(|e| match e {
                SealError::PinMismatch(_) => KvError::Forbidden(
                    "this Space's sealing key changed since its first sign-in; refusing to send a \
                     password. If you replaced the computer, remove the Space and add it again"
                        .into(),
                ),
                e => KvError::Backend(format!("pin the Space's sealing key: {e}")),
            })?;
        Ok(Recipient { guest_id, key })
    }

    async fn call_sealed(&self, envelope: Vec<u8>) -> KvResult<Vec<u8>> {
        let r = self
            .env()?
            .driver()
            .call_sealed_tool(pb::CallSealedToolRequest {
                sealed_call: envelope,
                timeout: wire_timeout(),
            })
            .await
            .map_err(|_| driver_error("sealed call"))?
            .into_inner();
        Ok(r.sealed_result)
    }
}

fn cannot_seal() -> KvError {
    KvError::Unsupported(
        "this Space cannot receive a sealed sign-in, and a password is never sent unsealed; \
         update its cua-spacesd (or create the Space again from a current image)"
            .into(),
    )
}

/// The driver-owned browser profile the Keyvault signs in with when the
/// caller names no tab. Named, so a later `browser_prepare` with the same
/// profile finds the session cookies there.
pub const KEYVAULT_PROFILE: &str = "cua-keyvault";

fn driver_error(tool: &str) -> KvError {
    KvError::Backend(format!("cua-driver {tool} failed during sign-in"))
}

/// cua-driver sends a window id above 2^53 - 1 as its decimal string so
/// JSON-double clients keep it exact (#5617); smaller ids are integers.
fn window_id(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn accepted(tool: &str, r: DriverReply) -> KvResult<Value> {
    if r.is_error || r.structured["status"] == "refused" {
        return Err(driver_error(tool));
    }
    Ok(r.structured)
}

async fn call_ok(d: &dyn Driver, tool: &str, args: Value) -> KvResult<Value> {
    accepted(
        tool,
        d.call(tool, args).await.map_err(|_| driver_error(tool))?,
    )
}

fn cdp_args(tab: &BrowserRef, method: &str, params: Value) -> Value {
    json!({
        "session": tab.session, "target_id": tab.target_id, "tab_id": tab.tab_id,
        "method": method, "params": params,
    })
}

fn cdp_result(mut reply: Value) -> KvResult<Value> {
    if reply["status"] != "ok"
        || !reply["result"].is_object()
        || reply["result"].get("exceptionDetails").is_some()
    {
        return Err(driver_error("browser_cdp"));
    }
    Ok(reply["result"].take())
}

async fn cdp(d: &dyn Driver, tab: &BrowserRef, method: &str, params: Value) -> KvResult<Value> {
    cdp_result(call_ok(d, "browser_cdp", cdp_args(tab, method, params)).await?)
}

/// [`cdp`] for the call that carries the credentials: the whole call, its tab
/// included, is sealed to `to`, and only an answer `to` sealed counts.
async fn cdp_sealed(
    d: &dyn Driver,
    to: &Recipient,
    tab: &BrowserRef,
    method: &str,
    params: Value,
) -> KvResult<Value> {
    let call = json!({"name": "browser_cdp", "arguments": cdp_args(tab, method, params)});
    let call = Zeroizing::new(call.to_string());
    let (envelope, reply_key) = cua_machine_seal::seal_for_reply(
        to.key,
        &to.guest_id,
        purpose::KEYVAULT_SITE_LOGIN,
        call.as_bytes(),
    )
    .map_err(|_| KvError::Backend("could not seal the sign-in".into()))?;
    let failed = || driver_error("browser_cdp");
    let sealed = d
        .call_sealed(envelope.to_bytes())
        .await
        .map_err(|_| failed())?;
    let result = reply_key.open(&sealed).map_err(|_| failed())?;
    let result: SealedResult = serde_json::from_slice(&result).map_err(|_| failed())?;
    let reply = DriverReply {
        is_error: result.is_error,
        structured: result.structured,
    };
    cdp_result(accepted("browser_cdp", reply)?)
}

/// Opens a driver-owned isolated Chromium on `url` and binds its tab.
async fn open_own_tab(d: &dyn Driver, session: &str, url: &str) -> KvResult<BrowserRef> {
    let prepared = call_ok(
        d,
        "browser_prepare",
        json!({"session": session, "allow_launch": true,
               "profile": {"mode": "isolated_named", "name": KEYVAULT_PROFILE}}),
    )
    .await?;
    let pid = prepared
        .get("prepared_pid")
        .and_then(Value::as_i64)
        .ok_or_else(|| KvError::Backend("cua-driver browser_prepare returned no pid".into()))?;
    // The window appears shortly after the launch: bounded poll.
    let mut window = None;
    for _ in 0..60 {
        let w = call_ok(d, "list_windows", json!({"session": session})).await?;
        window = w
            .get("windows")
            .and_then(Value::as_array)
            .and_then(|ws| {
                ws.iter().find(|x| {
                    x.get("pid").and_then(Value::as_i64) == Some(pid)
                        && x.get("window_id").and_then(window_id).is_some()
                })
            })
            .and_then(|x| x.get("window_id").and_then(window_id));
        if window.is_some() {
            break;
        }
        d.pause(Duration::from_millis(250)).await;
    }
    let window_id = window.ok_or_else(|| {
        KvError::Backend("the browser the Keyvault opened never showed a window".into())
    })?;
    let bound = call_ok(
        d,
        "get_browser_state",
        json!({"session": session, "pid": pid, "window_id": window_id}),
    )
    .await?;
    let target_id = bound["target_id"]
        .as_str()
        .ok_or_else(|| KvError::Backend("cua-driver bound no browser target".into()))?
        .to_string();
    let tabs = bound
        .get("tabs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tab = tabs
        .iter()
        .find(|t| t.get("active").and_then(Value::as_bool) == Some(true))
        .or_else(|| tabs.first())
        .and_then(|t| t.get("tab_id").and_then(Value::as_str))
        .ok_or_else(|| KvError::Backend("the Keyvault's browser has no tab".into()))?
        .to_string();
    let browser = BrowserRef {
        session: Some(session.to_owned()),
        target_id: Some(target_id),
        tab_id: Some(tab),
    };
    cdp(d, &browser, "Page.navigate", json!({"url": url})).await?;
    Ok(browser)
}

// Only a live, editable password input in the top-level document can receive
// the call. Returning a node by reference pins its execution context in CDP.
// A navigation between discovery and fill invalidates the object id.
const FIND_PASSWORD: &str =
    r#"document.querySelector('input[type=password]:enabled:not([readonly])')"#;
const FILL_FORM: &str = r#"function(expectedOrigin, username, password) {
    const current = () => window === window.top && location.origin === expectedOrigin &&
        this.ownerDocument === document && this.isConnected && this.type === 'password' &&
        !this.disabled && !this.readOnly;
    if (!current()) return 'stale';
    const form = this.form;
    const fields = Array.from(form ? form.elements : document.querySelectorAll('input, button'))
        .filter(el => el.form === form && !el.disabled);
    const index = fields.indexOf(this);
    if (index < 0) return 'stale';
    const user = fields.slice(0, index).reverse().find(el =>
        el instanceof HTMLInputElement && !el.readOnly && ['text', 'email', 'tel'].includes(el.type));
    const submit = fields.slice(index + 1).find(el => el.type === 'submit');
    const allowed = () => current() && this.form === form &&
        (!form || new URL(form.action).origin === expectedOrigin) &&
        (!submit || (submit.isConnected && submit.form === form &&
            (!submit.hasAttribute('formaction') || new URL(submit.formAction).origin === expectedOrigin)));
    if (!allowed()) return 'stale';
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
    const write = (el, value) => {
        setValue.call(el, value);
        el.dispatchEvent(new Event('input', {bubbles:true}));
        el.dispatchEvent(new Event('change', {bubbles:true}));
    };
    if (user && username) write(user, username);
    if (!allowed()) return 'stale';
    write(this, password);
    if (!submit) return 'filled';
    if (!allowed() || submit.disabled) return 'stale';
    submit.click();
    return 'submitted';
}"#;

fn wrong_origin() -> KvError {
    KvError::Forbidden("the Keyvault fills a saved login only on its exact origin".into())
}

async fn password_field(d: &dyn Driver, tab: &BrowserRef, origin: &str) -> KvResult<String> {
    // A newly opened tab can briefly be about:blank, and some forms mount
    // asynchronously. Only the browser's top frame can authorize a fill.
    let expression = format!(
        "window === window.top && location.origin === {} && {FIND_PASSWORD}",
        json!(origin)
    );
    for _ in 0..20 {
        let tree = cdp(d, tab, "Page.getFrameTree", json!({})).await?;
        let frame = &tree["frameTree"]["frame"];
        let url = frame["url"].as_str().ok_or_else(wrong_origin)?;
        if url != "about:blank" {
            if origin_of(url).as_deref() != Some(origin) || frame["securityOrigin"] != origin {
                return Err(wrong_origin());
            }
            let node = cdp(
                d,
                tab,
                "Runtime.evaluate",
                json!({
                    "expression": expression, "returnByValue": false,
                }),
            )
            .await?;
            if node["result"]["subtype"] == "node"
                && let Some(id) = node["result"]["objectId"].as_str()
            {
                return Ok(id.to_owned());
            }
        }
        d.pause(Duration::from_millis(250)).await;
    }
    Err(KvError::NotFound(
        "no password field on the approved sign-in page".into(),
    ))
}

/// Whether `path` holds `secret`, as it is or percent-encoded.
fn reveals(path: &str, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    // Every byte escaped the way a form value is, so decoding undoes only
    // the percent-encoding.
    let value = path.replace('+', "%2B").replace('&', "%26");
    path.contains(secret)
        || url::form_urlencoded::parse(format!("p={value}").as_bytes())
            .any(|(_, decoded)| decoded.contains(secret))
}

/// Signs in: checks the Space can open a sealed call, binds or opens the
/// tab, checks its origin, types the saved login and submits. See the module
/// docs.
pub async fn fill_with_driver(d: &dyn Driver, fill: &LoginFill) -> KvResult<LoginFilled> {
    let recipient = d.recipient().await?;
    let session = fill
        .browser
        .session
        .clone()
        .unwrap_or_else(|| format!("cua-keyvault-{:08x}", rand::random::<u32>()));
    let browser = match (&fill.browser.target_id, &fill.browser.tab_id) {
        (Some(_), Some(_)) => BrowserRef {
            session: Some(session),
            ..fill.browser.clone()
        },
        (None, None) => open_own_tab(d, &session, &fill.url).await?,
        _ => {
            return Err(KvError::Invalid(
                "name both the browser target_id and tab_id, or neither".into(),
            ));
        }
    };
    let field = password_field(d, &browser, &fill.origin).await?;
    let call = cdp_sealed(
        d,
        &recipient,
        &browser,
        "Runtime.callFunctionOn",
        json!({
            "objectId": field,
            "functionDeclaration": FILL_FORM,
            "arguments": [
                {"value": fill.origin}, {"value": fill.username}, {"value": fill.password.as_str()},
            ],
            "returnByValue": true,
        }),
    )
    .await;
    // Navigation can already have released the old document.
    let _ = cdp(
        d,
        &browser,
        "Runtime.releaseObject",
        json!({"objectId": field}),
    )
    .await;
    let submitted = match call?["result"]["value"].as_str() {
        Some("submitted") => true,
        Some("filled") => false,
        Some("stale") => return Err(wrong_origin()),
        _ => return Err(driver_error("browser_cdp")),
    };
    // Never return URL credentials, query parameters or fragments from the
    // sign-in redirect. A missing post-navigation URL does not undo a fill.
    let page_url = cdp(d, &browser, "Page.getFrameTree", json!({}))
        .await
        .ok()
        .and_then(|tree| url::Url::parse(tree["frameTree"]["frame"]["url"].as_str()?).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(|url| format!("{}{}", url.origin().ascii_serialization(), url.path()))
        .filter(|url| !reveals(url, &fill.password) && !reveals(url, &fill.username))
        .unwrap_or_default();
    Ok(LoginFilled {
        submitted,
        page_url,
        browser,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_machine_seal::{MachineKeypair, ReplayGuard, SealedEnvelope};
    use std::sync::Mutex;

    const ORIGIN: &str = "https://login.example.test";
    const TEST_PASSWORD: &str = "synthetic-secret";
    const GUEST: &str = "guest-1";

    struct FakeDriver {
        keypair: MachineKeypair,
        replay: ReplayGuard,
        /// Why this Space has no key to seal to, when it has none.
        no_recipient: Option<fn() -> KvError>,
        /// The Space's key is not the one the login was sealed to.
        other_key: bool,
        /// The answer is not one the Space sealed.
        forged_answer: bool,
        calls: Mutex<Vec<String>>,
        frame: Option<Value>,
        outcome: Option<&'static str>,
        no_field: bool,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                keypair: MachineKeypair::generate(),
                replay: ReplayGuard::new(),
                no_recipient: None,
                other_key: false,
                forged_answer: false,
                calls: Mutex::default(),
                frame: None,
                outcome: None,
                no_field: false,
            }
        }
    }

    impl FakeDriver {
        fn run(&self, tool: &str, args: Value) -> KvResult<DriverReply> {
            let operation = args["method"].as_str().unwrap_or(tool);
            self.calls.lock().unwrap().push(operation.to_owned());
            if tool == "browser_cdp" {
                assert_eq!(args["target_id"], "bt-1");
                assert_eq!(args["tab_id"], "tab-1");
                assert_eq!(args["session"], "login");
            }
            let params = &args["params"];
            let result = match operation {
                "browser_prepare" => json!({"prepared_pid": 42}),
                "list_windows" => {
                    json!({"windows":[{"pid":42, "window_id":"8150598731930175945"}]})
                }
                "get_browser_state" => {
                    assert_eq!(args["window_id"], 8_150_598_731_930_175_945_i64);
                    json!({"target_id":"bt-1","tabs":[{"tab_id":"tab-1","active":true}]})
                }
                "Page.navigate" => {
                    assert_eq!(params["url"], "https://login.example.test/signin");
                    json!({})
                }
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame": self.frame.clone().unwrap_or_else(|| json!({
                        "url":format!("{ORIGIN}/signin?password={TEST_PASSWORD}#token"),"securityOrigin":ORIGIN
                    }))}})
                }
                "Runtime.evaluate" => {
                    let expression = params["expression"].as_str().unwrap();
                    assert!(expression.contains(&format!("location.origin === {}", json!(ORIGIN))));
                    assert!(!expression.contains(TEST_PASSWORD));
                    if self.no_field {
                        json!({"result":{"subtype":"null"}})
                    } else {
                        json!({"result":{"subtype":"node","objectId":"field-1"}})
                    }
                }
                "Runtime.callFunctionOn" => {
                    assert_eq!(params["objectId"], "field-1");
                    assert_eq!(params["arguments"][0]["value"], ORIGIN);
                    assert!(params["arguments"][1]["value"] == "test-user");
                    assert!(params["arguments"][2]["value"] == TEST_PASSWORD);
                    assert!(
                        !params["functionDeclaration"]
                            .as_str()
                            .unwrap()
                            .contains(TEST_PASSWORD)
                    );
                    match self.outcome {
                        Some("refuse") => {
                            return Ok(DriverReply {
                                is_error: false,
                                structured: json!({"status":"refused", "refusal":{"code":TEST_PASSWORD}}),
                            });
                        }
                        Some("error") => return Err(KvError::Backend(TEST_PASSWORD.into())),
                        Some("exception") => {
                            json!({"result":{"type":"object"}, "exceptionDetails":{"text":TEST_PASSWORD}})
                        }
                        outcome => json!({"result":{"value": outcome.unwrap_or("submitted")}}),
                    }
                }
                "Runtime.releaseObject" => json!({}),
                _ => panic!("unexpected operation"),
            };
            Ok(DriverReply {
                is_error: false,
                structured: if tool == "browser_cdp" {
                    json!({"status":"ok","result":result})
                } else {
                    result
                },
            })
        }
    }

    #[async_trait::async_trait]
    impl Driver for FakeDriver {
        async fn call(&self, tool: &str, args: Value) -> KvResult<DriverReply> {
            let text = args.to_string();
            assert!(!text.contains(TEST_PASSWORD) && !text.contains("test-user"));
            assert_ne!(args["method"], "Runtime.callFunctionOn");
            self.run(tool, args)
        }

        async fn recipient(&self) -> KvResult<Recipient> {
            if let Some(why) = self.no_recipient {
                return Err(why());
            }
            let key = if self.other_key {
                MachineKeypair::generate().public()
            } else {
                self.keypair.public()
            };
            Ok(Recipient {
                guest_id: GUEST.into(),
                key,
            })
        }

        /// Opens the envelope the way cua-spacesd does.
        async fn call_sealed(&self, wire: Vec<u8>) -> KvResult<Vec<u8>> {
            assert!(
                !wire
                    .windows(TEST_PASSWORD.len())
                    .any(|w| w == TEST_PASSWORD.as_bytes())
            );
            assert!(!wire.windows(9).any(|w| w == b"test-user"));
            let envelope = SealedEnvelope::from_bytes(&wire).unwrap();
            let (call, reply) = cua_machine_seal::open_for_reply(
                &self.keypair,
                GUEST,
                purpose::KEYVAULT_SITE_LOGIN,
                &self.replay,
                &envelope,
            )
            .map_err(|e| KvError::Backend(e.to_string()))?;
            let mut call: Value = serde_json::from_slice(&call).unwrap();
            assert_eq!(call["name"], "browser_cdp");
            let r = self.run("browser_cdp", call["arguments"].take())?;
            let result = json!({"is_error": r.is_error, "structured": r.structured});
            if self.forged_answer {
                return Ok(result.to_string().into_bytes());
            }
            reply
                .seal(result.to_string().as_bytes())
                .map_err(|e| KvError::Backend(e.to_string()))
        }

        async fn pause(&self, _: Duration) {}
    }

    fn fill() -> LoginFill {
        LoginFill {
            url: format!("{ORIGIN}/signin"),
            origin: ORIGIN.into(),
            username: "test-user".into(),
            password: TEST_PASSWORD.to_owned().into(),
            browser: BrowserRef {
                session: Some("login".into()),
                target_id: Some("bt-1".into()),
                tab_id: Some("tab-1".into()),
            },
        }
    }

    #[tokio::test]
    async fn opens_its_own_tab_and_submits_once() {
        let driver = FakeDriver::default();
        let mut request = fill();
        request.browser.target_id = None;
        request.browser.tab_id = None;
        let out = fill_with_driver(&driver, &request).await.unwrap();
        assert!(out.submitted);
        assert_eq!(out.browser.tab_id.as_deref(), Some("tab-1"));
        assert_eq!(out.page_url, request.url);
        assert_eq!(
            *driver.calls.lock().unwrap(),
            [
                "browser_prepare",
                "list_windows",
                "get_browser_state",
                "Page.navigate",
                "Page.getFrameTree",
                "Runtime.evaluate",
                "Runtime.callFunctionOn",
                "Runtime.releaseObject",
                "Page.getFrameTree",
            ]
        );
    }

    #[tokio::test]
    async fn refuses_foreign_or_opaque_frames_before_sending_credentials() {
        for frame in [
            json!({"url":"https://login.example.test.evil.test/", "securityOrigin": ORIGIN}),
            json!({"url":"https://login.example.test:8080/", "securityOrigin": ORIGIN}),
            json!({"url":ORIGIN, "securityOrigin":"null"}),
            json!({"url":ORIGIN}),
        ] {
            let driver = FakeDriver {
                frame: Some(frame),
                ..Default::default()
            };
            assert!(matches!(
                fill_with_driver(&driver, &fill()).await,
                Err(KvError::Forbidden(_))
            ));
            assert_eq!(*driver.calls.lock().unwrap(), ["Page.getFrameTree"]);
        }
    }

    #[tokio::test]
    async fn requires_a_field_but_does_not_require_a_submit_button() {
        let driver = FakeDriver {
            no_field: true,
            ..Default::default()
        };
        assert!(matches!(
            fill_with_driver(&driver, &fill()).await,
            Err(KvError::NotFound(_))
        ));
        assert!(
            !driver
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|op| op == "Runtime.callFunctionOn")
        );
        let driver = FakeDriver {
            outcome: Some("filled"),
            ..Default::default()
        };
        assert!(!fill_with_driver(&driver, &fill()).await.unwrap().submitted);
    }

    #[tokio::test]
    async fn never_retries_or_exposes_credentials_on_error_or_document_change() {
        for outcome in ["refuse", "error", "exception", "stale"] {
            let driver = FakeDriver {
                outcome: Some(outcome),
                ..Default::default()
            };
            let err = fill_with_driver(&driver, &fill()).await.unwrap_err();
            assert!(!err.to_string().contains(TEST_PASSWORD));
            let calls = driver.calls.lock().unwrap();
            assert_eq!(
                calls
                    .iter()
                    .filter(|op| op.as_str() == "Runtime.callFunctionOn")
                    .count(),
                1
            );
            assert_eq!(calls.last().unwrap(), "Runtime.releaseObject");
        }
    }

    #[tokio::test]
    async fn a_space_that_cannot_open_a_sealed_call_is_refused_before_any_call() {
        let driver = FakeDriver {
            no_recipient: Some(cannot_seal),
            ..Default::default()
        };
        assert!(matches!(
            fill_with_driver(&driver, &fill()).await,
            Err(KvError::Unsupported(_))
        ));
        assert!(driver.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_login_sealed_to_another_key_types_nothing_and_is_not_sent_again() {
        let driver = FakeDriver {
            other_key: true,
            ..Default::default()
        };
        let err = fill_with_driver(&driver, &fill()).await.unwrap_err();
        assert!(!err.to_string().contains(TEST_PASSWORD));
        assert_eq!(
            *driver.calls.lock().unwrap(),
            [
                "Page.getFrameTree",
                "Runtime.evaluate",
                "Runtime.releaseObject"
            ]
        );
    }

    /// Whatever carries the connection cannot report a sign-in of its own.
    #[tokio::test]
    async fn an_answer_the_space_did_not_seal_is_a_failure() {
        let driver = FakeDriver {
            forged_answer: true,
            ..Default::default()
        };
        assert!(matches!(
            fill_with_driver(&driver, &fill()).await,
            Err(KvError::Backend(_))
        ));
    }

    #[test]
    fn a_credential_in_the_page_path_is_noticed_when_it_is_encoded() {
        for path in [
            "/a/p@ss w+rd&1",
            "/a/p%40ss%20w+rd&1",
            "/%70%40ss%20w%2Brd%261/b",
        ] {
            assert!(reveals(path, "p@ss w+rd&1"), "{path}");
        }
        assert!(!reveals("/home", "p@ss w+rd&1"));
        assert!(!reveals("/home", ""));
    }
}
