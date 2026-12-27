//! A fake `lume serve` for the hermetic Lume tests: an in-memory VM table
//! behind a minimal HTTP/1.1 server that records every API call.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cua_vmm::lume::{LumeConfig, LumeRuntime};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Temp CUA_HOME for the whole test binary (set once, before any runtime
/// reads it), so owned-VM records never touch the real `~/.cua`. HOME stays:
/// the live test's `lume ssh` finds VMs under the real `~/.lume`.
pub fn temp_home() -> &'static std::path::Path {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    HOME.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        // SAFETY: set once, first thing in every test, before other threads
        // of this test read the environment.
        unsafe {
            std::env::set_var("CUA_HOME", d.path().join(".cua"));
        }
        d
    })
    .path()
}

/// Records `name` as a VM this (temp) cua home created, as a start does: Cua
/// touches no other VM in Lume.
#[allow(dead_code)]
pub fn own(name: &str) {
    temp_home();
    cua_vmm::lume::OwnedVms::default().mark(name, cua_vmm::lume::OwnedKind::Instance, None);
}

/// Custom handler for `POST /lume/vms` in [`FakeLume`].
pub type CreateHandler = fn(&mut FakeLume, &str) -> (u16, Value);

#[derive(Default)]
pub struct FakeLume {
    pub vms: BTreeMap<String, Value>,
    /// `METHOD path body` for every request.
    pub calls: Vec<(String, String, Value)>,
    pub fail_set: bool,
    /// `POST /lume/vms/:name/run` never answers (a boot a cancelled create
    /// cut off).
    pub hang_run: bool,
    /// `POST /lume/vms` never answers (a create a cancelled start cut off).
    pub hang_create: bool,
    /// `DELETE /lume/vms/:name` returns HTTP 500 and keeps the VM.
    pub fail_delete: bool,
    /// Requests whose path ends with this are carried out, then answered only
    /// after a while (a caller that stops waiting meanwhile).
    pub slow: Option<&'static str>,
    /// Custom handler for `POST /lume/vms` (Linux VM creation).
    pub on_create: Option<CreateHandler>,
    /// Hook run after a `GET /lume/vms/:name` response is computed.
    pub after_get: Option<fn(&mut FakeLume, &str)>,
    /// When true, `GET /lume/vms/:name` returns HTTP 500.
    pub fail_get: bool,
    /// Observe local metadata at the boot request, before `finish_start`.
    pub before_run: Option<fn(&str)>,
    /// A booted VM stops on its own before it gets an address (the guest
    /// crashed: "stopped while booting").
    pub boot_fails: bool,
    /// How `POST /lume/pull/start` pulls go; `None` refuses them.
    pub pull: Option<FakePull>,
    /// Polls each async pull has had so far, by VM name.
    pub pulling: BTreeMap<String, u64>,
    /// The server stopped (a killed `lume serve`): it accepts nothing more.
    pub dead: bool,
    /// A Lume with vsock forwards: a run with `forwards` reports these host
    /// ports (guest port as a string key) with the guest agent answering.
    pub vsock_forwards: Option<Value>,
    /// Number of `GET /lume/vms/:name` polls after `suspend` that still report
    /// `running` before flipping to `stopped` (simulates delayed lock release).
    pub suspend_running_polls: u32,
    /// Number of `POST /lume/vms/:name/run` calls that return 202 while
    /// leaving the VM `stopped` (simulates an async `runVM` failure).
    pub run_stays_stopped: u32,
    /// Number of `GET /lume/vms/:name` polls after `run` of a saved-state VM
    /// that keep `savedState: true` before reporting it consumed.
    pub restore_polls: u32,
}

/// An async pull: it reports `step` more bytes of `total` on each
/// `GET /lume/vms/:name`, then after `polls` polls ends as `end` says.
#[derive(Clone)]
pub struct FakePull {
    pub polls: u64,
    pub step: u64,
    pub total: u64,
    pub end: PullEnd,
}

#[derive(Clone, PartialEq)]
pub enum PullEnd {
    /// The pull finishes: a stopped VM of that name.
    Completes,
    /// Lume reports the pull failed with this cause.
    Fails(String),
    /// The pull is gone and no VM was made (cancelled outside the SDK).
    Vanishes,
    /// `lume serve`, and the pull inside it, die.
    ServeDies,
}

/// What [`handle`] answers when the fake's serve just died: no response.
const DIE: u16 = 0;

fn not_found(name: &str) -> (u16, Value) {
    (
        404,
        json!({ "message": format!("Virtual machine not found: {name}") }),
    )
}

fn handle(st: &mut FakeLume, method: &str, path: &str, body: Value) -> (u16, Value) {
    st.calls
        .push((method.to_string(), path.to_string(), body.clone()));
    let name = path.strip_prefix("/lume/vms/").unwrap_or("");
    match (method, path) {
        ("GET", "/lume/host/status") => (200, json!({ "status": "ok" })),
        ("POST", "/lume/pull/start") => {
            let Some(_) = st.pull else {
                return (404, json!({ "message": "no route" }));
            };
            let vm = body["name"].as_str().unwrap().to_string();
            st.pulling.insert(vm.clone(), 0);
            (202, json!({ "message": "Pull started", "name": vm }))
        }
        ("GET", _) if st.pulling.contains_key(name) => {
            let pull = st.pull.clone().unwrap();
            let n = st.pulling.get_mut(name).unwrap();
            *n += 1;
            if *n <= pull.polls {
                let done = (*n * pull.step).min(pull.total);
                return (
                    200,
                    json!({
                        "name": name, "status": "pulling",
                        "downloadProgress": done as f64 * 100.0 / pull.total as f64,
                        "downloadedBytes": done, "totalBytes": pull.total,
                        "bytesPerSecond": 1000.0
                    }),
                );
            }
            match pull.end {
                PullEnd::Completes => {
                    st.pulling.remove(name);
                    let vm = json!({
                        "name": name, "os": "macOS", "cpuCount": 4, "memorySize": 8u64 << 30,
                        "diskSize": { "allocated": 1u64 << 30, "total": 150u64 << 30 },
                        "display": "1024x768", "status": "stopped"
                    });
                    st.vms.insert(name.to_string(), vm.clone());
                    (200, vm)
                }
                PullEnd::Fails(cause) => (
                    400,
                    json!({ "message": format!("Pull failed for '{name}': {cause}") }),
                ),
                PullEnd::Vanishes => {
                    st.pulling.remove(name);
                    not_found(name)
                }
                PullEnd::ServeDies => {
                    st.pulling.clear();
                    st.dead = true;
                    (DIE, Value::Null)
                }
            }
        }
        ("POST", "/lume/vms/clone") => {
            let src = body["name"].as_str().unwrap();
            let new = body["newName"].as_str().unwrap().to_string();
            let with_state = body["withSavedState"].as_bool().unwrap_or(false);
            let Some(mut vm) = st.vms.get(src).cloned() else {
                return not_found(src);
            };
            if vm["status"] == "running" {
                return (
                    400,
                    json!({ "message": format!("VM '{src}' is already running") }),
                );
            }
            vm["name"] = json!(new);
            vm["savedState"] = json!(with_state && vm["savedState"].as_bool().unwrap_or(false));
            st.vms.insert(new, vm);
            (200, json!({ "message": "cloned" }))
        }
        ("POST", "/lume/vms") => {
            let vm = body["name"].as_str().unwrap_or("").to_string();
            if let Some(on_create) = st.on_create {
                on_create(st, &vm)
            } else {
                (404, json!({ "message": "no route POST /lume/vms" }))
            }
        }
        ("GET", "/lume/vms") => (200, Value::Array(st.vms.values().cloned().collect())),
        ("GET", _) => {
            if st.fail_get {
                return (500, json!({ "message": "lume error" }));
            }
            let resp = match st.vms.get_mut(name) {
                Some(vm) => {
                    if let Some(left) = vm.get("stoppingPolls").and_then(Value::as_u64) {
                        if left > 0 {
                            vm["stoppingPolls"] = json!(left - 1);
                        } else {
                            vm.as_object_mut().unwrap().remove("stoppingPolls");
                            vm["status"] = json!("stopped");
                        }
                    }
                    if let Some(left) = vm.get("restoringPolls").and_then(Value::as_u64) {
                        if left > 0 {
                            vm["restoringPolls"] = json!(left - 1);
                        } else {
                            vm.as_object_mut().unwrap().remove("restoringPolls");
                            vm["savedState"] = json!(false);
                        }
                    }
                    let seen = vm.clone();
                    if vm.get("crashing").is_some() {
                        vm["status"] = json!("stopped");
                    }
                    (200, seen)
                }
                None => not_found(name),
            };
            if let Some(after_get) = st.after_get {
                after_get(st, name);
            }
            resp
        }
        ("PATCH", _) => {
            if st.fail_set {
                return (400, json!({ "message": "set refused" }));
            }
            let Some(vm) = st.vms.get_mut(name) else {
                return not_found(name);
            };
            assert_eq!(vm["status"], "stopped", "lume set needs a stopped VM");
            if let Some(c) = body.get("cpu") {
                vm["cpuCount"] = c.clone();
            }
            if let Some(m) = body.get("memory").and_then(Value::as_str) {
                let mb: u64 = m.strip_suffix("MB").unwrap().parse().unwrap();
                vm["memorySize"] = json!(mb << 20);
            }
            (
                200,
                json!({ "message": "VM settings updated successfully" }),
            )
        }
        ("POST", p) if p.ends_with("/suspend") => {
            let name = p
                .trim_start_matches("/lume/vms/")
                .trim_end_matches("/suspend");
            let polls = st.suspend_running_polls;
            let Some(vm) = st.vms.get_mut(name) else {
                return not_found(name);
            };
            vm["savedState"] = json!(true);
            vm["ipAddress"] = Value::Null;
            if polls > 0 {
                vm["status"] = json!("running");
                vm["stoppingPolls"] = json!(polls);
            } else {
                vm["status"] = json!("stopped");
            }
            (200, json!({ "message": "VM suspended", "name": name }))
        }
        ("POST", p) if p.ends_with("/run") => {
            let name = p.trim_start_matches("/lume/vms/").trim_end_matches("/run");
            if let Some(before_run) = st.before_run {
                before_run(name);
            }
            let stay_stopped = if st.run_stays_stopped > 0 {
                st.run_stays_stopped -= 1;
                true
            } else {
                false
            };
            let restore_polls = st.restore_polls;
            let boot_fails = st.boot_fails;
            let vsock_forwards = st.vsock_forwards.clone();
            let Some(vm) = st.vms.get_mut(name) else {
                return not_found(name);
            };
            if stay_stopped {
                return (202, json!({ "message": "starting" }));
            }
            vm["status"] = json!("running");
            if vm["savedState"].as_bool().unwrap_or(false) {
                if restore_polls > 0 {
                    vm["restoringPolls"] = json!(restore_polls);
                } else {
                    vm["savedState"] = json!(false);
                }
            }
            if boot_fails {
                // Seen running once, then stopped, never with an address.
                vm["crashing"] = json!(true);
            } else {
                vm["ipAddress"] = json!("192.0.2.10");
            }
            let wants_forwards = body["forwards"].as_array().is_some_and(|f| !f.is_empty());
            if let (Some(forwards), true) = (&vsock_forwards, wants_forwards) {
                vm["vsock"] = json!(true);
                vm["forwards"] = forwards.clone();
            }
            (202, json!({ "message": "starting" }))
        }
        ("POST", p) if p.ends_with("/stop") => {
            let name = p.trim_start_matches("/lume/vms/").trim_end_matches("/stop");
            let Some(vm) = st.vms.get_mut(name) else {
                return not_found(name);
            };
            vm["status"] = json!("stopped");
            vm["ipAddress"] = Value::Null;
            (202, json!({ "message": "stopping" }))
        }
        ("POST", p) if p.ends_with("/rename") => {
            let name = p
                .trim_start_matches("/lume/vms/")
                .trim_end_matches("/rename");
            let Some(mut vm) = st.vms.remove(name) else {
                return not_found(name);
            };
            vm["name"] = body["newName"].clone();
            let new = body["newName"].as_str().unwrap().to_string();
            st.vms.insert(new, vm);
            (200, json!({}))
        }
        ("DELETE", _) if st.fail_delete => (500, json!({ "message": "lume error" })),
        ("DELETE", _) => match st.vms.remove(name) {
            Some(_) => (200, json!({})),
            None => not_found(name),
        },
        _ => (
            404,
            json!({ "message": format!("no route {method} {path}") }),
        ),
    }
}

/// Minimal HTTP/1.1 server (one request per connection, like lume).
pub async fn serve(state: Arc<Mutex<FakeLume>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let url = format!("http://{addr}");
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            // A dead serve closes its socket: later connects are refused.
            if state.lock().unwrap().dead {
                return;
            }
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Bounded read: headers + body never exceed 1 MiB here.
                let (head_end, len) = loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 || buf.len() > 1 << 20 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + len && buf.len() <= 1 << 20 {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut first = head.lines().next().unwrap_or("").split(' ');
                let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let body = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
                let hang = {
                    let st = state.lock().unwrap();
                    (method == "POST" && path.ends_with("/run") && st.hang_run)
                        || (method == "POST" && path == "/lume/vms" && st.hang_create)
                };
                if hang {
                    state
                        .lock()
                        .unwrap()
                        .calls
                        .push((method.to_string(), path.to_string(), body));
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    return;
                }
                let (code, resp) = handle(&mut state.lock().unwrap(), method, path, body);
                if code == DIE {
                    // Wake the accept loop so it sees the serve died.
                    let _ = tokio::net::TcpStream::connect(addr).await;
                    return;
                }
                let slow = state.lock().unwrap().slow;
                if slow.is_some_and(|s| path.ends_with(s)) {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                let resp = resp.to_string();
                let out = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = s.write_all(out.as_bytes()).await;
            });
        }
    });
    url
}

/// A [`LumeRuntime`] on the fake at `url`, with its state under the test
/// binary's temp home and short timeouts.
pub fn runtime(url: String) -> LumeRuntime {
    let home = temp_home();
    LumeRuntime::new(LumeConfig {
        channel: cua_home::channel::CuaChannel::Stable,
        url,
        spawn_serve: false,
        allow_install: false,
        root: home.join("lume-root"),
        ip_timeout: Duration::from_secs(10),
        pull_timeout: Duration::from_secs(10),
        leases_path: home.join("no-leases").display().to_string(),
    })
}
