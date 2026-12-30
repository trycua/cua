//! What a container build asks of the engine, and what it leaves there.
//! Hermetic: a fake Docker API on a Unix socket.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use cua_image::builder::{BuildOptions, BuildStep, build_container, build_container_into_engine};
use cua_vmm::container::{ContainerConfig, ContainerRuntime};
use cua_vmm::network::{Mode, ModeHold, hold_mode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BASE: &str = "base:1";
const IMAGE: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";

#[derive(Default)]
struct Engine {
    /// Containers by name: id, labels, state.
    containers: BTreeMap<String, (String, Value, &'static str)>,
    /// Every container ever made, by name.
    made: Vec<String>,
    /// The decoded target of each image import.
    imports: Vec<String>,
    /// `repo:tag` of each image named.
    tags: Vec<String>,
    /// Commands never end.
    stall: bool,
}

/// `%41` and `+` of a query, decoded.
fn decoded(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(c) => {
                out.push(c);
                i += 3;
            }
            None => {
                out.push(if b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

fn param(query: &str, key: &str) -> String {
    query
        .split('&')
        .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
        .map(decoded)
        .unwrap_or_default()
}

fn handle(st: &mut Engine, method: &str, target: &str, body: Value) -> (u16, Value) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    // Without the `/v1.xx` prefix.
    let path = path
        .strip_prefix("/v")
        .and_then(|p| p.find('/').map(|i| &p[i..]))
        .unwrap_or(path);
    let path = decoded(path);
    let gone = (404, json!({ "message": "No such object" }));
    if path == "/containers/json" {
        return (200, json!([]));
    }
    if path == "/containers/create" {
        let name = param(query, "name");
        if st.containers.contains_key(&name) {
            return (409, json!({ "message": "name in use" }));
        }
        let id = format!("id-{}", st.made.len());
        st.made.push(name.clone());
        let made = (id.clone(), body["Labels"].clone(), "created");
        st.containers.insert(name, made);
        return (201, json!({ "Id": id, "Warnings": [] }));
    }
    if let Some(rest) = path.strip_prefix("/containers/") {
        let (wanted, verb) = rest.split_once('/').unwrap_or((rest, ""));
        let found = st
            .containers
            .iter()
            .find(|(n, c)| *n == wanted || c.0 == wanted)
            .map(|(n, _)| n.clone());
        let Some(name) = found else { return gone };
        if method == "DELETE" {
            st.containers.remove(&name);
            return (204, Value::Null);
        }
        let (id, labels, state) = st.containers.get_mut(&name).unwrap();
        return match (method, verb) {
            ("GET", "json") => (
                200,
                json!({
                    "Id": id, "Name": format!("/{name}"),
                    "Config": { "Labels": labels }, "State": { "Status": state },
                }),
            ),
            ("POST", "start") => {
                *state = "running";
                (204, Value::Null)
            }
            ("POST", "stop" | "kill") => {
                *state = "exited";
                (204, Value::Null)
            }
            ("POST", "exec") => (201, json!({ "Id": "e1" })),
            _ => (500, json!({ "message": "unexpected" })),
        };
    }
    if path == "/images/create" {
        st.imports.push(decoded(query));
        return (200, json!({ "status": format!("sha256:{IMAGE}") }));
    }
    if let Some(rest) = path.strip_prefix("/images/") {
        if rest.ends_with("/tag") {
            st.tags
                .push(format!("{}:{}", param(query, "repo"), param(query, "tag")));
            return (201, Value::Null);
        }
        let name = rest.strip_suffix("/json").unwrap_or(rest);
        if method != "GET" || (name.contains("built") && !st.tags.iter().any(|t| t == name)) {
            return gone;
        }
        return (
            200,
            json!({
                "Id": format!("sha256:{IMAGE}"),
                "Os": "linux",
                "Architecture": cua_vmm::Arch::host().oci(),
                "Config": {
                    "Env": ["PATH=/bin", "PRICE=5$US"],
                    "Entrypoint": ["/entry", "--flag"],
                    "Cmd": ["serve"],
                    "WorkingDir": "/srv",
                    "ExposedPorts": { "53/udp": {} },
                },
            }),
        );
    }
    match path.as_str() {
        "/exec/e1/json" => (200, json!({ "ID": "e1", "Running": false, "ExitCode": 0 })),
        "/networks/bridge" => (
            200,
            json!({ "Id": "net", "Name": "bridge", "Driver": "bridge" }),
        ),
        "/info" => (
            200,
            json!({ "NCPU": 4, "Runtimes": { "runc": { "path": "runc" } } }),
        ),
        "/_ping" | "/version" => (200, json!({})),
        _ => gone,
    }
}

async fn answer(mut c: tokio::net::UnixStream, engine: Arc<Mutex<Engine>>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match c.read_u8().await {
            Ok(b) => head.push(b),
            Err(_) => return,
        }
    }
    let head = String::from_utf8(head).unwrap();
    let lower = head.to_ascii_lowercase();
    let mut body = Vec::new();
    if lower.contains("transfer-encoding: chunked") {
        while !body.ends_with(b"0\r\n\r\n") {
            match c.read_u8().await {
                Ok(b) => body.push(b),
                Err(_) => return,
            }
        }
    } else {
        let len = lower
            .lines()
            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0usize);
        body.resize(len, 0);
        if c.read_exact(&mut body).await.is_err() {
            return;
        }
    }
    let mut words = head.split(' ');
    let (method, target) = (words.next().unwrap(), words.next().unwrap());
    if target.ends_with("/exec/e1/start") {
        if engine.lock().unwrap().stall {
            // Until the client goes away.
            let _ = c.read_u8().await;
            return;
        }
        // Long enough for builds at once to meet.
        tokio::time::sleep(Duration::from_millis(100)).await;
        // One frame of standard output: `0`, which is also root's `id -u`.
        let _ = c
            .write_all(
                b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\n\
                  Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n\x01\0\0\0\0\0\0\x010",
            )
            .await;
        return;
    }
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (code, out) = handle(&mut engine.lock().unwrap(), method, target, body);
    let out = match out {
        Value::Null => String::new(),
        v => format!("{v}\n"),
    };
    let reply = format!(
        "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
        out.len()
    );
    let _ = c.write_all(reply.as_bytes()).await;
}

struct Lab {
    rt: Arc<ContainerRuntime>,
    engine: Arc<Mutex<Engine>>,
    dir: tempfile::TempDir,
    /// The secure default network needs a real engine.
    _open: ModeHold,
}

async fn lab() -> Lab {
    let open = hold_mode(Mode::Legacy);
    static HOME: Once = Once::new();
    HOME.call_once(|| {
        let home = tempfile::tempdir().unwrap().keep();
        // SAFETY: set once, by the first test to hold the mode; the others
        // wait for it before they read the environment.
        unsafe { std::env::set_var("CUA_HOME", home.join(".cua")) }
    });
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let engine = Arc::new(Mutex::new(Engine::default()));
    let state = engine.clone();
    tokio::spawn(async move {
        while let Ok((c, _)) = listener.accept().await {
            tokio::spawn(answer(c, state.clone()));
        }
    });
    let cfg = ContainerConfig {
        endpoint: Some(format!("unix://{}", sock.display())),
        prefer_gvisor: false,
        ..ContainerConfig::default()
    };
    Lab {
        rt: Arc::new(ContainerRuntime::connect(cfg).await.unwrap()),
        engine,
        dir,
        _open: open,
    }
}

fn env(k: &str, v: &str) -> BuildStep {
    BuildStep::Env(BTreeMap::from([(k.to_string(), v.to_string())]))
}

impl Lab {
    fn options(&self, out: &str) -> BuildOptions {
        BuildOptions::new(self.dir.path().join(out))
    }

    /// Waits for the engine to have no container left.
    async fn emptied(&self) -> bool {
        for _ in 0..100 {
            if self.engine.lock().unwrap().containers.is_empty() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

/// The engine reads the image's config as Dockerfile lines, where a bare
/// `$name` is a variable: a password or a price came out with a hole in it.
#[tokio::test]
async fn an_image_keeps_values_the_engine_would_expand() {
    let lab = lab().await;
    let steps = [env("PASSWORD", r#"pa$$word$HOME "q" C:\$x"#)];
    let opts = lab.options("out");
    build_container_into_engine(&lab.rt, BASE, &steps, &opts, "built", "one", None)
        .await
        .unwrap();
    let sent = lab.engine.lock().unwrap().imports.join("\n");
    for line in [
        r#"ENV PASSWORD="pa\$\$word\$HOME \"q\" C:\\\$x""#,
        r#"ENV PRICE="5\$US""#,
        r#"ENTRYPOINT ["/entry","--flag"]"#,
        "WORKDIR /srv",
        "EXPOSE 53/udp",
    ] {
        assert!(sent.contains(line), "no {line} in {sent}");
    }
}

/// Both name their container after the image: each took the other's for a
/// leftover and removed it.
#[tokio::test]
async fn builds_of_one_image_at_once_make_it_once() {
    let lab = lab().await;
    let steps = [env("A", "1")];
    let opts = lab.options("out");
    let build = || build_container_into_engine(&lab.rt, BASE, &steps, &opts, "built", "two", None);
    let (a, b) = tokio::join!(build(), build());
    a.unwrap();
    b.unwrap();
    let e = lab.engine.lock().unwrap();
    assert_eq!(e.made.len(), 1, "{:?}", e.made);
    assert_eq!(e.tags, ["built:two"]);
    assert!(e.containers.is_empty());
}

/// A build that runs out of time is dropped where it stands.
#[tokio::test]
async fn a_build_that_is_given_up_leaves_no_container() {
    let lab = lab().await;
    lab.engine.lock().unwrap().stall = true;
    let steps = [env("A", "1")];
    let opts = lab.options("out");
    let build = build_container_into_engine(&lab.rt, BASE, &steps, &opts, "built", "three", None);
    let given_up = tokio::time::timeout(Duration::from_secs(2), build).await;
    assert!(given_up.is_err(), "{given_up:?}");
    assert_eq!(lab.engine.lock().unwrap().made.len(), 1);
    assert!(lab.emptied().await, "the build container still runs");

    let opts = lab.options("packed");
    let build = build_container(&lab.rt, BASE, &steps, &opts, None);
    let given_up = tokio::time::timeout(Duration::from_secs(2), build).await;
    assert!(given_up.is_err(), "{given_up:?}");
    assert_eq!(lab.engine.lock().unwrap().made.len(), 2);
    assert!(lab.emptied().await, "the build container still runs");
}

/// Without its entrypoint an image runs its arguments as the command.
#[tokio::test]
async fn a_packed_image_keeps_the_config_of_its_base() {
    let lab = lab().await;
    let steps = [env("PATH", "/opt/bin:/bin"), BuildStep::Expose(8080)];
    let opts = lab.options("out");
    let out = build_container(&lab.rt, BASE, &steps, &opts, None)
        .await
        .unwrap();
    let image: Value = serde_json::from_slice(&out.image.unwrap().config).unwrap();
    let config = &image["config"];
    assert_eq!(config["Entrypoint"], json!(["/entry", "--flag"]));
    assert_eq!(config["Cmd"], json!(["serve"]));
    assert_eq!(config["Env"], json!(["PATH=/opt/bin:/bin", "PRICE=5$US"]));
    assert_eq!(
        config["ExposedPorts"],
        json!({ "53/udp": {}, "8080/tcp": {} })
    );
}

/// Two builds of one process must not run in one container.
#[tokio::test]
async fn packed_builds_at_once_have_a_container_each() {
    let lab = lab().await;
    let steps = [env("A", "1")];
    let (one, two) = (lab.options("one"), lab.options("two"));
    let (a, b) = tokio::join!(
        build_container(&lab.rt, BASE, &steps, &one, None),
        build_container(&lab.rt, BASE, &steps, &two, None),
    );
    a.unwrap();
    b.unwrap();
    let mut made = lab.engine.lock().unwrap().made.clone();
    made.dedup();
    assert_eq!(made.len(), 2, "{made:?}");
    assert!(lab.emptied().await);
}
