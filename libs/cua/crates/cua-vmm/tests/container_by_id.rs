//! A container start talks to the engine about the container it verified or
//! created, by id, and never about whatever holds the name. Hermetic: a fake
//! Docker API on a Unix socket. In a test binary of its own because it holds
//! the process-wide network mode (the secure default needs a real engine).

#![cfg(all(feature = "container", unix))]

use std::sync::{Arc, Mutex};

use cua_vmm::container::{ContainerConfig, ContainerRuntime};
use cua_vmm::network::{Mode, hold_mode};
use cua_vmm::{ImageSource, Runtime, StartSpec};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NAME: &str = "by-id";

#[derive(Default)]
struct Engine {
    /// The container named [`NAME`]: its id, labels and state.
    container: Option<(String, Value, &'static str)>,
    /// The next start fails: the container's network is gone.
    network_gone: bool,
    /// `METHOD path body` of every request about a container that is no lookup
    /// of the name.
    seen: Vec<(String, Value)>,
}

fn handle(st: &mut Engine, method: &str, target: &str, body: Value) -> (u16, Value) {
    let path = target.split('?').next().unwrap_or("");
    // Without the `/v1.xx` prefix.
    let path = path
        .strip_prefix("/v")
        .and_then(|p| p.find('/').map(|i| &p[i..]))
        .unwrap_or(path);
    if path != format!("/containers/{NAME}/json")
        && (path.starts_with("/containers/") || method != "GET")
    {
        st.seen.push((format!("{method} {path}"), body.clone()));
    }
    let gone = (404, json!({ "message": "No such container" }));
    if path == "/containers/json" {
        return (200, json!([]));
    }
    if path == "/containers/create" {
        st.container = Some(("made-id".into(), body["Labels"].clone(), "created"));
        return (201, json!({ "Id": "made-id", "Warnings": [] }));
    }
    if let Some(rest) = path.strip_prefix("/containers/") {
        let (wanted, verb) = rest.split_once('/').unwrap_or((rest, ""));
        let Some((id, labels, state)) = st.container.as_mut() else {
            return gone;
        };
        if wanted != NAME && wanted != id {
            return gone;
        }
        return match (method, verb) {
            ("GET", "json") => (
                200,
                json!({
                    "Id": id, "Name": format!("/{NAME}"),
                    "Config": { "Labels": labels }, "State": { "Status": state },
                }),
            ),
            ("POST", "start") if std::mem::take(&mut st.network_gone) => {
                (404, json!({ "message": "network 0123 not found" }))
            }
            ("POST", "start") => {
                *state = "running";
                (204, Value::Null)
            }
            ("POST", "stop") => {
                *state = "exited";
                (204, Value::Null)
            }
            _ => (500, json!({ "message": "unexpected" })),
        };
    }
    match path {
        "/networks/bridge" => (
            200,
            json!({ "Id": "net", "Name": "bridge", "Driver": "bridge" }),
        ),
        "/networks/bridge/connect" | "/networks/bridge/disconnect" => (200, Value::Null),
        "/info" => (
            200,
            json!({ "NCPU": 4, "Runtimes": { "runc": { "path": "runc" } } }),
        ),
        p if p.starts_with("/images/") => (200, json!({ "Id": "sha256:img" })),
        "/_ping" | "/version" => (200, json!({})),
        _ => (404, json!({ "message": "unhandled" })),
    }
}

async fn runtime(dir: &std::path::Path) -> (ContainerRuntime, Arc<Mutex<Engine>>) {
    let sock = dir.join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let state = Arc::new(Mutex::new(Engine::default()));
    let engine = state.clone();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let engine = engine.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, len) = loop {
                    match c.read(&mut chunk).await {
                        Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..at]).to_string();
                        let len = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0usize);
                        break (head, len);
                    }
                };
                let start = head.len() + 4;
                while buf.len() < start + len {
                    match c.read(&mut chunk).await {
                        Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let body = serde_json::from_slice(&buf[start..]).unwrap_or(Value::Null);
                let mut first = head.split_whitespace();
                let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let (code, out) = handle(&mut engine.lock().unwrap(), method, target, body);
                let out = if out.is_null() {
                    String::new()
                } else {
                    out.to_string()
                };
                let reply = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                    out.len()
                );
                let _ = c.write_all(reply.as_bytes()).await;
            });
        }
    });
    let cfg = ContainerConfig {
        endpoint: Some(format!("unix://{}", sock.display())),
        prefer_gvisor: false,
        ..ContainerConfig::default()
    };
    (ContainerRuntime::connect(cfg).await.unwrap(), state)
}

/// What was asked of the engine since the last call, without reads.
fn changes(state: &Mutex<Engine>) -> Vec<(String, Value)> {
    let seen = std::mem::take(&mut state.lock().unwrap().seen);
    for (request, _) in &seen {
        assert!(!request.contains(NAME), "by name: {request}");
    }
    seen.into_iter()
        .filter(|(r, _)| !r.starts_with("GET "))
        .collect()
}

fn requests(changes: &[(String, Value)]) -> Vec<&str> {
    changes.iter().map(|(r, _)| r.as_str()).collect()
}

#[tokio::test]
async fn a_start_and_a_network_repair_address_the_container_by_id() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: set once, before any other thread of this test binary's only
    // test reads the environment.
    unsafe {
        std::env::set_var("CUA_HOME", home.path().join(".cua"));
    }
    let _open = hold_mode(Mode::Legacy);
    let dir = tempfile::tempdir().unwrap();
    let (rt, state) = runtime(dir.path()).await;

    // Created, then started by the id the engine gave.
    let mut spec = StartSpec::new(NAME, ImageSource::oci("alpine:3.20"));
    spec.container_runtime = Some("runc".into());
    let inst = rt.start(&spec).await.unwrap();
    assert_eq!(inst.endpoints.container_id.as_deref(), Some("made-id"));
    assert_eq!(
        requests(&changes(&state)),
        ["POST /containers/create", "POST /containers/made-id/start"]
    );

    // Started and resumed again by the verified id.
    rt.stop(NAME).await.unwrap();
    changes(&state);
    rt.start(&spec).await.unwrap();
    assert_eq!(
        requests(&changes(&state)),
        ["POST /containers/made-id/start"]
    );

    // Its network went away: the container is moved by its id too.
    rt.stop(NAME).await.unwrap();
    changes(&state);
    state.lock().unwrap().network_gone = true;
    rt.resume(NAME).await.unwrap();
    let seen = changes(&state);
    assert_eq!(
        requests(&seen),
        [
            "POST /containers/made-id/start",
            "POST /networks/bridge/disconnect",
            "POST /networks/bridge/connect",
            "POST /containers/made-id/start",
        ]
    );
    for (_, body) in &seen[1..3] {
        assert_eq!(body["Container"], "made-id");
    }
}
