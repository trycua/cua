//! The Daytona toolbox at the wire over mock Spaces: statuses and error
//! codes the generated clients depend on (daytona_toolbox_api_client 0.225.0
//! `_response_types_map` per call), bulk transfer framing, session rules.

use cua_compat::backend::mock::MockBackend;
use cua_compat::{Gateway, GatewayOptions, Provider};
use serde_json::{Value, json};
use std::sync::Arc;

struct Gw {
    gw: Gateway,
    http: reqwest::Client,
    api: String,
    id: String,
    mock: Arc<MockBackend>,
    _dir: tempfile::TempDir,
}

async fn start() -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let mut o = GatewayOptions::new(Provider::Daytona);
    o.listen = "127.0.0.1:0".parse().unwrap();
    o.host_port = 0;
    o.dir = Some(dir.path().to_path_buf());
    o.create_default_user = false;
    // A user the mock guest has: file calls name it to the agent.
    o.default_user = "alice".into();
    let mock = Arc::new(MockBackend::new());
    let gw = Gateway::start(o, Some(mock.clone())).await.unwrap();
    let api = format!("http://{}/api", gw.api_addr);
    let http = reqwest::Client::new();
    let sb: Value = http
        .post(format!("{api}/sandbox"))
        .bearer_auth(&gw.api_key)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = sb["id"].as_str().unwrap().to_string();
    Gw {
        gw,
        http,
        api,
        id,
        mock,
        _dir: dir,
    }
}

/// A `files[0]` bulk-upload body: `(content type, body)`.
fn upload_body(path: &str, data: &[u8]) -> (String, Vec<u8>) {
    let b = "testboundary7f3a";
    let mut body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"files[0].path\"\r\n\r\n{path}\r\n--{b}\r\nContent-Disposition: form-data; name=\"files[0].file\"; filename=\"f\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
}

impl Gw {
    async fn upload(&self, path: &str, data: &[u8]) -> u16 {
        let (ct, body) = upload_body(path, data);
        self.tb(reqwest::Method::POST, "/files/bulk-upload")
            .header("content-type", ct)
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    fn tb(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(m, format!("{}/toolbox/{}{path}", self.api, self.id))
            .bearer_auth(&self.gw.api_key)
    }
}

#[tokio::test]
async fn a_command_past_its_timeout_is_a_408_with_the_daemon_code() {
    let g = start().await;
    let r = g
        .tb(reqwest::Method::POST, "/process/execute")
        .json(&json!({"command": "sleep 20000", "timeout": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 408);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "PROCESS_EXECUTION_TIMEOUT");
    assert_eq!(b["source"], "DAYTONA_DAEMON");
    assert_eq!(b["statusCode"], 408);
}

#[tokio::test]
async fn files_report_their_own_codes_and_bulk_parts_are_matched_by_filename_star() {
    let g = start().await;
    let r = g
        .tb(reqwest::Method::GET, "/files/info?path=/nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let b: Value = r.json().await.unwrap();
    assert_eq!(
        (b["code"].as_str(), b["source"].as_str()),
        (Some("FILE_NOT_FOUND"), Some("DAYTONA_DAEMON"))
    );
    // bulk download: one good part, one error part with structured details, a non-ASCII name
    assert_eq!(g.upload("/tmp/naïve.txt", b"data").await, 200);
    let r = g
        .tb(reqwest::Method::POST, "/files/bulk-download")
        .json(&json!({"paths": ["/tmp/naïve.txt", "/tmp/missing"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let ct = r.headers()["content-type"].to_str().unwrap().to_string();
    assert!(ct.starts_with("multipart/form-data; boundary="));
    let body = r.text().await.unwrap();
    assert!(
        body.contains("filename*=UTF-8''%2Ftmp%2Fna%C3%AFve.txt"),
        "{body}"
    );
    assert!(body.contains("name=\"error\""), "{body}");
    assert!(
        body.contains("\"code\":\"FILE_NOT_FOUND\"")
            && body.contains("\"source\":\"DAYTONA_DAEMON\""),
        "{body}"
    );
}

/// A file is passed on as it is read, not held whole first: its body comes in
/// pieces, and is all there.
#[tokio::test]
async fn a_bulk_download_streams_its_files() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const SIZE: usize = 20 << 20;
    let g = start().await;
    assert_eq!(g.upload("/tmp/big", &vec![b'z'; SIZE]).await, 200);
    let body = json!({"paths": ["/tmp/big"]}).to_string();
    let mut s = tokio::net::TcpStream::connect(g.gw.api_addr).await.unwrap();
    let head = format!(
        "POST /api/toolbox/{}/files/bulk-download HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        g.id,
        g.gw.api_key,
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let start = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    // One HTTP chunk is what the gateway had in hand at once.
    let (mut at, mut largest, mut whole) = (start, 0, Vec::new());
    loop {
        let end = at + raw[at..].windows(2).position(|w| w == b"\r\n").unwrap();
        let line = std::str::from_utf8(&raw[at..end]).unwrap();
        let n = usize::from_str_radix(line, 16).unwrap();
        if n == 0 {
            break;
        }
        whole.extend_from_slice(&raw[end + 2..end + 2 + n]);
        largest = largest.max(n);
        at = end + 2 + n + 2;
    }
    assert!(largest <= 4 << 20, "{largest} bytes at once");
    assert_eq!(whole.iter().filter(|b| **b == b'z').count(), SIZE);
    let text = String::from_utf8_lossy(&whole);
    assert!(text.contains(&format!("Content-Length: {SIZE}\r\n")));
}

/// `/files/replace` holds the text it changes, so neither the file nor what
/// it becomes may be of any size.
#[tokio::test]
async fn a_replace_refuses_what_it_could_not_hold() {
    let g = start().await;
    let replace = async |value: String| -> Value {
        g.tb(reqwest::Method::POST, "/files/replace")
            .json(&json!({"files": ["/tmp/big", "/tmp/small"], "pattern": "a", "newValue": value}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    };
    g.upload("/tmp/big", &vec![b'a'; (64 << 20) + 1]).await;
    g.upload("/tmp/small", b"banana").await;
    let r = replace("o".into()).await;
    assert_eq!(r[0]["success"], false);
    assert!(r[0]["error"].as_str().unwrap().contains("larger than"));
    assert_eq!(r[1]["success"], true, "{}", r[1]);
    // A small file that would become a huge one.
    g.upload("/tmp/big", &vec![b'a'; 1 << 20]).await;
    let r = replace("0123456789".repeat(10)).await;
    assert_eq!(r[0]["success"], false, "{}", r[0]);
}

#[tokio::test]
async fn statuses_follow_the_generated_clients() {
    let g = start().await;
    let r = g
        .tb(reqwest::Method::POST, "/process/session")
        .json(&json!({"sessionId": "s"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = g
        .tb(reqwest::Method::POST, "/process/session")
        .json(&json!({"sessionId": "s"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409, "creating a session twice");
    let r = g
        .tb(reqwest::Method::DELETE, "/process/session/s")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = g
        .tb(reqwest::Method::DELETE, "/process/session/s")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "PROCESS_NOT_FOUND");
    // delete file: 204, then 404 with the file code
    g.upload("/tmp/a", b"1").await;
    assert_eq!(
        g.tb(reqwest::Method::DELETE, "/files?path=/tmp/a")
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let r = g
        .tb(reqwest::Method::DELETE, "/files?path=/tmp/a")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "FILE_NOT_FOUND");
}

#[tokio::test]
async fn a_move_does_not_replace_its_destination() {
    let g = start().await;
    for name in ["/tmp/m1", "/tmp/m2"] {
        g.upload(name, name.as_bytes()).await;
    }
    let r = g
        .tb(
            reqwest::Method::POST,
            "/files/move?source=/tmp/m1&destination=/tmp/m2",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409, "{}", r.text().await.unwrap());
    let r = g
        .tb(
            reqwest::Method::POST,
            "/files/move?source=/tmp/m1&destination=/tmp/m3",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn sandbox_level_errors_come_from_the_api_not_the_daemon() {
    let g = start().await;
    let r = g
        .http
        .post(format!("{}/toolbox/no-such-sandbox/process/execute", g.api))
        .bearer_auth(&g.gw.api_key)
        .json(&json!({"command": "echo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.json::<Value>().await.unwrap()["source"], "DAYTONA_API");
}

#[tokio::test]
async fn file_calls_name_the_sandbox_user_to_an_agent_that_switches_users() {
    // The mock agent switches users by capability and is not root itself:
    // a file call without `run_as` would run as the agent, not as the
    // sandbox's user (`alice` here).
    let g = start().await;
    let r = g
        .tb(
            reqwest::Method::POST,
            "/files/folder?path=/tmp/new/d&mode=755",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    g.upload("/tmp/m1", b"1").await;
    let r = g
        .tb(
            reqwest::Method::POST,
            "/files/move?source=/tmp/m1&destination=/tmp/m2",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let r = g
        .tb(reqwest::Method::DELETE, "/files?path=/tmp/m2")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let name = g.mock.created.lock().await[0].name.clone();
    let st = g.mock.state(&name).await.unwrap();
    let o = &st.observed;
    assert_eq!(o.run_as_of("MakeDir", "/tmp/new/d"), ["alice"]);
    assert_eq!(o.run_as_of("Stat", "/tmp/m2"), ["alice"]);
    assert_eq!(o.run_as_of("Move", "/tmp/m1"), ["alice"]);
    assert_eq!(o.run_as_of("Remove", "/tmp/m2"), ["alice"]);
}

/// Deleting a session ends what waits in it too: a queued command does not
/// start once the one before it is over. One worker: the delete must get
/// through while the first command's start still holds the guest up.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_deleted_session_starts_nothing_more() {
    use std::time::Duration;
    let g = start().await;
    let name = g.mock.names().await[0].clone();
    let state = g.mock.state(&name).await.unwrap();
    let commands = |s: &cua_spacesd_client::testing::MockState| -> Vec<String> {
        let all = s.started_processes().into_iter();
        all.filter_map(|p| p.config?.env.get("CUA_SESSION_CMD").cloned())
            .collect()
    };
    // The first command takes until it is let go, or gives up so that a delete
    // that waits for it fails the test.
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(Some(wait));
    *state.script_handler.lock().unwrap() = Some(Arc::new(move |_, line| {
        if !line.contains(".cua-sessions/") || !line.contains("eval") {
            return None;
        }
        let held = wait.lock().unwrap().take();
        if let Some(wait) = held {
            let _ = wait.recv_timeout(Duration::from_secs(20));
        }
        Some((0, vec![], vec![]))
    }));
    let post = |path: &str, body: Value| g.tb(reqwest::Method::POST, path).json(&body).send();
    post("/process/session", json!({"sessionId": "s"}))
        .await
        .unwrap();
    for c in ["first", "second"] {
        let body = json!({"command": c, "runAsync": true});
        let r = post("/process/session/s/exec", body).await.unwrap();
        assert_eq!(r.status(), 200);
    }
    while commands(&state).is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let r = g
        .tb(reqwest::Method::DELETE, "/process/session/s")
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    go.send(()).expect("the delete waited for the command");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(commands(&state), ["first"]);
}

/// A language server sees the sandbox's environment, as its other processes do.
#[tokio::test]
async fn a_language_server_has_the_sandboxs_environment() {
    let g = start().await;
    let r = g
        .tb(reqwest::Method::POST, "/env")
        .json(&json!({"set": {"MY_SETTING": "x"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let name = g.mock.names().await[0].clone();
    let state = g.mock.state(&name).await.unwrap();
    // It is installed, and ends at once: only its start matters here.
    *state.script_handler.lock().unwrap() = Some(Arc::new(|_, _| Some((0, vec![], vec![]))));
    g.tb(reqwest::Method::POST, "/lsp/start")
        .json(&json!({"languageId": "python", "pathToProject": "/tmp"}))
        .send()
        .await
        .unwrap();
    let started = state.started_processes();
    let mut configs = started.iter().filter_map(|p| p.config.as_ref());
    let server = configs
        .find(|c| c.args.iter().any(|a| a.contains("exec pylsp")))
        .expect("the server was started");
    assert_eq!(server.env.get("MY_SETTING").map(String::as_str), Some("x"));
}
