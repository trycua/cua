//! What a failed or misled operation leaves in the engine, against a Docker
//! API that answers as each test says and records what it was sent.

use std::sync::Mutex as StdMutex;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// The id of the container and of the image the engine makes.
const ID: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";

/// The requests that change something (`METHOD target`) and their bodies.
type Sent = Arc<StdMutex<Vec<(String, String)>>>;

/// A runtime on an engine that answers `reply(method, target)`, else `{}`.
/// An exec's stream is its output `x`, and its end.
fn engine(
    dir: &std::path::Path,
    reply: impl Fn(&str, &str) -> Option<(u16, String)> + Send + Sync + 'static,
) -> (ContainerRuntime, Sent) {
    let sock = dir.join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let sent = Sent::default();
    let (log, reply) = (sent.clone(), Arc::new(reply));
    tokio::spawn(async move {
        while let Ok((c, _)) = listener.accept().await {
            tokio::spawn(answer(c, log.clone(), reply.clone()));
        }
    });
    let uri = format!("unix://{}", sock.display());
    let rt = ContainerRuntime {
        docker: Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap(),
        endpoint: EngineEndpoint {
            kind: EngineKind::NativeLinux,
            uri,
            source: "test".into(),
        },
        cfg: ContainerConfig {
            prefer_gvisor: false,
            ..ContainerConfig::default()
        },
        oci_runtime: Mutex::new(Some("runc".into())),
        engine_cpus: Mutex::new(Some(4)),
        snap: tokio::sync::OnceCell::new(),
        runsc_files: tokio::sync::OnceCell::new(),
        podman_version: tokio::sync::OnceCell::new(),
        engine_caps: tokio::sync::Mutex::new(None),
        claimed_creates: StdMutex::new(HashMap::new()),
    };
    (rt, sent)
}

async fn answer(
    mut c: tokio::net::UnixStream,
    log: Sent,
    reply: Arc<impl Fn(&str, &str) -> Option<(u16, String)>>,
) {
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
    if method != "GET" {
        log.lock().unwrap().push((
            format!("{method} {target}"),
            String::from_utf8_lossy(&body).into_owned(),
        ));
    }
    if target.contains("/exec/") && target.ends_with("/start") {
        let _ = c
            .write_all(
                b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\n\
                  Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n\x01\0\0\0\0\0\0\x01x",
            )
            .await;
        return;
    }
    let (status, body) = reply(method, target).unwrap_or((200, "{}".into()));
    let _ = c
        .write_all(
            format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
}

fn sent_to(sent: &Sent, what: &str) -> Vec<(String, String)> {
    let all = sent.lock().unwrap();
    all.iter()
        .filter(|(r, _)| r.contains(what))
        .cloned()
        .collect()
}

/// The engine takes what arrived of a cut-off archive for a whole image. It
/// must never get the checkpoint's name, not even until `tar` is asked.
#[tokio::test]
async fn a_cut_off_rootfs_is_never_named_as_the_checkpoint() {
    for (code, named) in [(2, false), (137, false), (0, true), (1, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (rt, sent) = engine(dir.path(), move |_, target| {
            if target.contains("/images/create") {
                return Some((200, format!("{{\"status\":\"sha256:{ID}\"}}\n")));
            }
            if target.contains("/tag?") {
                return Some((201, String::new()));
            }
            if target.contains("/containers/box/exec") {
                return Some((201, r#"{"Id":"e1"}"#.into()));
            }
            if target.contains("/exec/e1/json") {
                let v = serde_json::json!({ "ID": "e1", "Running": false, "ExitCode": code });
                return Some((200, v.to_string()));
            }
            (target.contains("/images/")).then(|| (200, "[]".into()))
        });
        let r = rt.import_rootfs("box", "cua-ck", "one", vec![]).await;
        assert_eq!(r.is_ok(), named, "tar exited {code}: {r:?}");
        let import = sent_to(&sent, "/images/create");
        assert_eq!(import.len(), 1);
        assert!(!import[0].0.contains("repo=cua-ck"), "{}", import[0].0);
        let tags = sent_to(&sent, "/tag?");
        assert_eq!(tags.len(), usize::from(named), "{tags:?}");
        for (t, _) in &tags {
            assert!(t.contains(ID) && t.contains("repo=cua-ck"), "{t}");
        }
        // What it did make goes.
        let removed = sent_to(&sent, "DELETE ");
        assert_eq!(removed.len(), usize::from(!named), "{removed:?}");
        assert!(removed.iter().all(|(r, _)| r.contains(ID)), "{removed:?}");
    }
}

/// `v` as the engine reads a word of a Dockerfile instruction, with nothing
/// in its environment.
fn as_read(v: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut cs = v.chars().peekable();
    while let Some(c) = cs.next() {
        match (c, quote) {
            ('\\', None) => out.extend(cs.next()),
            ('\\', Some(_)) => match cs.peek() {
                Some('"' | '$' | '\\') => out.extend(cs.next()),
                _ => out.push('\\'),
            },
            ('"', Some(_)) => quote = None,
            ('"', None) => quote = Some('"'),
            ('\'', None) => {
                out.extend(cs.by_ref().take_while(|c| *c != '\''));
            }
            ('$', _) => {
                while cs
                    .peek()
                    .is_some_and(|c| c.is_alphanumeric() || "_{}".contains(*c))
                {
                    cs.next();
                }
            }
            (c, _) => out.push(c),
        }
    }
    out
}

#[test]
fn a_checkpoint_keeps_values_the_engine_would_expand() {
    let values = [
        "pa$$word$HOME",
        "${PATH}",
        r"C:\dir\$x",
        r#"{"a": "b c"}"#,
        "it's",
        "plain value",
        "caf\u{e9}",
    ];
    for v in values {
        let cfg = bollard::models::ContainerConfig {
            env: Some(vec![format!("K={v}")]),
            working_dir: Some(format!("/{v}")),
            user: Some(v.into()),
            ..Default::default()
        };
        let changes = config_changes(Some(&cfg));
        let read = |prefix: &str| {
            let line = changes.iter().find_map(|c| c.strip_prefix(prefix));
            as_read(line.unwrap())
        };
        assert_eq!(read("ENV K="), v, "{changes:?}");
        assert_eq!(read("WORKDIR "), format!("/{v}"), "{changes:?}");
        assert_eq!(read("USER "), v, "{changes:?}");
    }
}

/// A container the engine did not remove may still run: it keeps its network
/// rules, and one it does remove has them until then.
#[tokio::test]
async fn a_failed_start_keeps_the_rules_until_its_container_is_gone() {
    crate::host::temp_home();
    for removes in [false, true] {
        let name = format!("rules-{removes}");
        let had = Arc::new(StdMutex::new(Vec::new()));
        let (seen, n) = (had.clone(), name.clone());
        let dir = tempfile::tempdir().unwrap();
        let (rt, sent) = engine(dir.path(), move |method, target| {
            let missing = || Some((404, r#"{"message":"No such container"}"#.to_string()));
            let failed = || Some((500, r#"{"message":"engine trouble"}"#.to_string()));
            match method {
                "POST" if target.contains("/containers/create") => {
                    Some((201, format!(r#"{{"Id":"{ID}","Warnings":[]}}"#)))
                }
                "POST" if target.contains(&format!("/{ID}/start")) => failed(),
                // The helper that writes the rules works.
                "POST" if target.ends_with("/start") => Some((204, String::new())),
                "POST" if target.ends_with("/exec") => Some((201, r#"{"Id":"e1"}"#.into())),
                "GET" if target.contains("/exec/") => {
                    Some((200, r#"{"ID":"e1","Running":false,"ExitCode":0}"#.into()))
                }
                "DELETE" if target.contains(&format!("/containers/{ID}")) => {
                    seen.lock()
                        .unwrap()
                        .push(egress::kept(&n).unwrap().is_some());
                    if removes {
                        Some((204, String::new()))
                    } else {
                        failed()
                    }
                }
                "GET" if target.contains("/images/") => Some((200, r#"{"Id":"sha256:i"}"#.into())),
                "GET" if target.contains("/json") && target.contains("/containers/") => missing(),
                _ => None,
            }
        });
        let mut spec = StartSpec::new(&name, ImageSource::oci("alpine:3.20"));
        spec.container_runtime = Some("runc".into());
        spec.network = Some(crate::network::NetworkSettings::none());
        let e = rt.start(&spec).await.unwrap_err();
        assert_eq!(
            *had.lock().unwrap(),
            [true],
            "{name}: {e} {:?}",
            sent.lock().unwrap()
        );
        assert_eq!(egress::kept(&name).unwrap().is_some(), !removes, "{name}");
    }
}

/// A sidecar shares its sandbox's network, so raw sockets in it would get
/// around the sandbox's rules.
#[tokio::test]
async fn a_sidecar_of_a_policed_sandbox_gets_no_raw_sockets() {
    crate::host::temp_home();
    let name = "raw-side";
    let mut spec = StartSpec::new(name, ImageSource::oci("alpine:3.20"));
    spec.container_runtime = Some("runc".into());
    spec.network = Some(crate::network::NetworkSettings::none());
    spec.egress.deny = vec!["all".into()];
    spec.sidecars = vec![SidecarSpec {
        name: "db".into(),
        image: "postgres:17".into(),
        command: None,
        env: Default::default(),
        ports: vec![],
    }];
    egress::keep(name, &egress::planned_kept(&spec).unwrap()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (rt, sent) = engine(dir.path(), |method, target| match method {
        "POST" if target.contains("/containers/create") => {
            Some((201, format!(r#"{{"Id":"{ID}","Warnings":[]}}"#)))
        }
        "POST" => Some((204, String::new())),
        _ if target.contains("/images/") => Some((200, r#"{"Id":"sha256:i"}"#.into())),
        _ => Some((404, r#"{"message":"No such container"}"#.into())),
    });
    rt.ensure_sidecars(&spec).await.unwrap();
    let made = sent_to(&sent, "/containers/create");
    assert_eq!(made.len(), 1);
    let body: serde_json::Value = serde_json::from_str(&made[0].1).unwrap();
    assert_eq!(
        body["HostConfig"]["CapDrop"],
        serde_json::json!(["NET_RAW"]),
        "{body}"
    );
}

/// A checkpoint "name" that leads out of the records: nothing it leads to is
/// read, removed or handed to the engine.
#[tokio::test]
async fn a_checkpoint_name_that_is_a_path_reaches_nothing() {
    crate::host::temp_home();
    let dir = tempfile::tempdir().unwrap();
    let (rt, sent) = engine(dir.path(), |_, _| None);
    let records = snapshot::records_dir("checkpoints");
    std::fs::create_dir_all(&records).unwrap();
    let planted = records.with_file_name("planted.json");
    let record = serde_json::json!({
        "name": "planted", "dir": "/etc", "engine": "unix:///elsewhere",
        "image_id": "i", "env": [], "cpus": 1, "memory_mb": 1, "created": 0,
    });
    std::fs::write(&planted, record.to_string()).unwrap();
    for bad in ["../planted", "a/b", ""] {
        let r = rt.delete_checkpoint(bad).await;
        assert!(planted.exists(), "{bad}");
        assert!(matches!(r, Err(VmmError::NotFound(_))), "{bad}: {r:?}");
        let r = rt.fork(bad, "forked").await;
        assert!(matches!(r, Err(VmmError::NotFound(_))), "{bad}: {r:?}");
    }
    assert!(sent.lock().unwrap().is_empty(), "{sent:?}");
}
