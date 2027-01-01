//! Replacing a stopped container, and the egress state of containers that share
//! a name, against an engine that keeps containers, files and images.

use std::collections::BTreeSet;
use std::sync::Mutex as StdMutex;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::*;
use crate::egress::EgressPolicy;

#[derive(Clone, Debug)]
struct Box_ {
    id: String,
    name: String,
    /// The create request.
    body: Value,
    state: &'static str,
    /// How often it was started.
    runs: u32,
    files: BTreeSet<String>,
    /// Anonymous volumes and those mounted by name: name and guest path.
    volumes: Vec<(String, String)>,
}

#[derive(Default)]
struct Engine {
    boxes: Vec<Box_>,
    images: HashMap<String, BTreeSet<String>>,
    volumes: BTreeSet<String>,
    made: usize,
    /// Requests that fail: `(verb, how many pass first, status, message)`.
    /// The verbs are `commit`, `create`, `start` and `rename`.
    fail: Vec<(&'static str, usize, u16, &'static str)>,
    /// A verb that never answers.
    hang: Option<&'static str>,
    /// Set running when a container is started: something else started it too.
    also_start: Option<String>,
    /// Written as the record of a container's name the moment it is removed:
    /// another start took the name.
    name_taken_by: Option<egress::Kept>,
    /// Written as a sandbox's record when a container is started: its policy
    /// was changed meanwhile.
    policy_set: Option<(String, egress::Kept)>,
    /// Commands run on the engine host, and `removed <id>` for a container
    /// removed in between.
    host: Vec<String>,
    /// The containers that were removed.
    gone: Vec<Box_>,
}

impl Engine {
    fn at(&self, wanted: &str) -> Option<usize> {
        self.boxes
            .iter()
            .position(|b| b.id == wanted || b.name == wanted)
    }

    fn named(&self, name: &str) -> Box_ {
        self.boxes[self.at(name).expect(name)].clone()
    }

    fn failure(&mut self, verb: &str) -> Option<(u16, String)> {
        let at = self.fail.iter().position(|f| f.0 == verb)?;
        if self.fail[at].1 > 0 {
            self.fail[at].1 -= 1;
            return None;
        }
        let (_, _, status, message) = self.fail.remove(at);
        Some((status, json!({ "message": message }).to_string()))
    }

    fn answer(&mut self, method: &str, target: &str, body: &[u8]) -> (u16, String) {
        let ok = |v: Value| (200, v.to_string());
        let missing = || (404, json!({"message": "No such object"}).to_string());
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let q = |k: &str| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(&format!("{k}=")))
                .unwrap_or_default()
                .replace("%2F", "/")
                .replace("%3A", ":")
        };
        let sent: Value = serde_json::from_slice(body).unwrap_or_default();
        let mut parts = path.trim_start_matches('/').split('/');
        let mut kind = parts.next().unwrap_or_default();
        if kind.starts_with('v') && kind[1..].starts_with(|c: char| c.is_ascii_digit()) {
            kind = parts.next().unwrap_or_default();
        }
        let rest: Vec<&str> = parts.collect();
        match (method, kind, rest.as_slice()) {
            ("GET", "info", _) => ok(json!({"NCPU": 4, "Runtimes": {"runc": {"path": "runc"}}})),
            ("GET", "version", _) => ok(json!({"Version": "29.0.0"})),
            ("GET", "networks", []) => ok(json!([])),
            ("GET", "networks", [net]) => ok(json!({
                "Id": format!("id-{net}"), "Name": net, "Driver": "bridge",
                "Options": {"com.docker.network.bridge.name": "br-test"},
                "IPAM": {"Config": [{"Subnet": "172.20.1.0/24", "Gateway": "172.20.1.1"}]},
            })),
            ("GET", "exec", _) => ok(json!({"ExitCode": 0})),
            ("POST", "commit", _) => {
                if let Some(f) = self.failure("commit") {
                    return f;
                }
                let Some(at) = self.at(&q("container")) else {
                    return missing();
                };
                let files = self.boxes[at].files.clone();
                self.images
                    .insert(format!("{}:{}", q("repo"), q("tag")), files);
                (201, json!({"Id": "sha256:committed"}).to_string())
            }
            ("GET", "images", _) => ok(json!({"Id": "sha256:image"})),
            ("DELETE", "images", rest) => {
                let image = rest.join("/").replace("%2F", "/").replace("%3A", ":");
                match self.images.remove(&image) {
                    Some(_) => ok(json!([{"Untagged": image}])),
                    None => missing(),
                }
            }
            ("DELETE", "volumes", [v]) => {
                if self
                    .boxes
                    .iter()
                    .any(|b| b.volumes.iter().any(|(n, _)| n == v))
                {
                    return (409, json!({"message": "volume is in use"}).to_string());
                }
                self.volumes.remove(*v);
                (204, String::new())
            }
            // The forks of a checkpoint; no list is asked for in full here.
            ("GET", "containers", ["json"]) => {
                let forks = self.boxes.iter().filter(|b| {
                    b.body["Labels"]["cua.vmm.source"]
                        .as_str()
                        .is_some_and(|s| query.contains(&format!("cua.vmm.source%3D{s}%22")))
                });
                ok(forks
                    .map(|b| json!({"Id": b.id, "Names": [format!("/{}", b.name)]}))
                    .collect())
            }
            ("POST", "containers", ["create"]) => self.create(&q("name"), sent),
            (_, "containers", [wanted, verb @ ..]) => {
                if *wanted == snapshot::HELPER_NAME {
                    return match (method, verb) {
                        ("POST", ["exec"]) => {
                            let cmd: Vec<&str> = sent["Cmd"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .collect();
                            self.host.push(cmd.join(" "));
                            (201, json!({"Id": "exec"}).to_string())
                        }
                        ("POST", ["start"]) => (204, String::new()),
                        _ => missing(),
                    };
                }
                let Some(at) = self.at(wanted) else {
                    return missing();
                };
                self.container(method, verb, at, &q)
            }
            _ => missing(),
        }
    }

    fn create(&mut self, name: &str, body: Value) -> (u16, String) {
        if name == snapshot::HELPER_NAME {
            return (201, json!({"Id": "helper", "Warnings": []}).to_string());
        }
        if let Some(f) = self.failure("create") {
            return f;
        }
        if self.at(name).is_some() {
            return (409, json!({"message": "name in use"}).to_string());
        }
        self.made += 1;
        let id = format!("{:064x}", self.made);
        let image = body["Image"].as_str().unwrap_or_default();
        let volumes = body["HostConfig"]["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                let s = |k: &str| m[k].as_str().unwrap_or_default().to_string();
                (s("Source"), s("Target"))
            })
            .collect();
        self.boxes.push(Box_ {
            id: id.clone(),
            name: name.into(),
            files: self.images.get(image).cloned().unwrap_or_default(),
            body,
            state: "created",
            runs: 0,
            volumes,
        });
        (201, json!({"Id": id, "Warnings": []}).to_string())
    }

    fn container(
        &mut self,
        method: &str,
        verb: &[&str],
        at: usize,
        q: &dyn Fn(&str) -> String,
    ) -> (u16, String) {
        let done = (204, String::new());
        match (method, verb) {
            ("GET", ["json"]) => {
                let b = &self.boxes[at];
                let networks: serde_json::Map<String, Value> =
                    b.body["NetworkingConfig"]["EndpointsConfig"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(k, v)| {
                            let v =
                                json!({"MacAddress": v["MacAddress"], "IPAddress": "172.20.1.2"});
                            (k.clone(), v)
                        })
                        .collect();
                let mounts: Vec<Value> = b
                    .volumes
                    .iter()
                    .map(
                        |(n, d)| json!({"Type": "volume", "Name": n, "Destination": d, "RW": true}),
                    )
                    .collect();
                let started = match b.runs {
                    0 => "0001-01-01T00:00:00Z".to_string(),
                    n => format!("2026-01-01T00:00:{n:02}Z"),
                };
                let v = json!({
                    "Id": b.id, "Name": format!("/{}", b.name), "Image": "sha256:image",
                    "Config": {
                        "Image": b.body["Image"], "Labels": b.body["Labels"],
                        "Env": b.body["Env"], "ExposedPorts": b.body["ExposedPorts"],
                    },
                    "HostConfig": b.body["HostConfig"],
                    "NetworkSettings": {"Networks": networks},
                    "Mounts": mounts,
                    "State": {
                        "Status": b.state, "Running": b.state == "running",
                        "Pid": 42, "ExitCode": 0, "StartedAt": started,
                    },
                });
                (200, v.to_string())
            }
            ("POST", ["start"]) => {
                if let Some(f) = self.failure("start") {
                    return f;
                }
                self.boxes[at].state = "running";
                self.boxes[at].runs += 1;
                if let Some((name, k)) = self.policy_set.take() {
                    egress::keep(&name, &k).unwrap();
                }
                if let Some(other) = self.also_start.take() {
                    let other = self.at(&other).unwrap();
                    self.boxes[other].state = "running";
                    self.boxes[other].runs += 1;
                }
                done
            }
            ("POST", ["stop" | "kill"]) => {
                self.boxes[at].state = "exited";
                done
            }
            ("POST", ["rename"]) => {
                if let Some(f) = self.failure("rename") {
                    return f;
                }
                let to = q("name");
                if self.at(&to).is_some() {
                    return (409, json!({"message": "name in use"}).to_string());
                }
                self.boxes[at].name = to;
                done
            }
            ("DELETE", []) => {
                if self.boxes[at].state == "running" && q("force") != "true" {
                    return (409, json!({"message": "is running"}).to_string());
                }
                let gone = self.boxes.remove(at);
                if let Some(k) = self.name_taken_by.take() {
                    egress::keep(&gone.name, &k).unwrap();
                }
                self.host.push(format!("removed {}", gone.id));
                self.gone.push(gone);
                done
            }
            ("PUT", ["archive"]) => (200, String::new()),
            _ => (404, json!({"message": "not found"}).to_string()),
        }
    }
}

async fn serve(mut c: tokio::net::UnixStream, engine: Arc<StdMutex<Engine>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        match c.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    };
    let text = String::from_utf8_lossy(&buf[..head]).to_string();
    let length = text
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0usize);
    while buf.len() < head + length {
        match c.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    }
    let mut words = text.split_whitespace();
    let method = words.next().unwrap_or_default();
    let target = words.next().unwrap_or_default();
    if method == "POST" && target.contains("/exec/") {
        // What the engine host's probes print, to every command.
        let out = b"gw=02:42:00:00:00:01\nveth=veth1\ndns=1.1.1.1\n";
        let mut reply = b"HTTP/1.1 101 UPGRADED\r\n\
            content-type: application/vnd.docker.multiplexed-stream\r\n\
            connection: Upgrade\r\nupgrade: tcp\r\n\r\n"
            .to_vec();
        reply.extend_from_slice(&[1, 0, 0, 0]);
        reply.extend_from_slice(&(out.len() as u32).to_be_bytes());
        reply.extend_from_slice(out);
        let _ = c.write_all(&reply).await;
        return;
    }
    let hang = engine.lock().unwrap().hang;
    if hang.is_some_and(|v| {
        method == "POST"
            && !target.contains(snapshot::HELPER_NAME)
            && target.contains(&format!("/{v}"))
    }) {
        std::future::pending::<()>().await;
    }
    let (status, body) = engine.lock().unwrap().answer(method, target, &buf[head..]);
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = c.write_all(reply.as_bytes()).await;
}

struct Lab {
    rt: ContainerRuntime,
    engine: Arc<StdMutex<Engine>>,
    _dir: tempfile::TempDir,
}

const TAKEN: &str = "driver failed: failed to bind host port for 127.0.0.1:32768: in use";

fn spec(name: &str) -> StartSpec {
    let mut s = StartSpec::new(name, ImageSource::oci("alpine:3.20")).port(8080);
    s.container_runtime = Some("runc".into());
    s
}

/// A restart: the container's own image and files.
fn again(name: &str) -> StartSpec {
    StartSpec {
        image: ImageSource::Existing,
        ..spec(name)
    }
}

fn lab() -> Lab {
    crate::host::temp_home();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let engine = Arc::new(StdMutex::new(Engine::default()));
    let served = engine.clone();
    tokio::spawn(async move {
        while let Ok((c, _)) = listener.accept().await {
            tokio::spawn(serve(c, served.clone()));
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
        engine_caps: tokio::sync::Mutex::new(Some((
            std::time::Instant::now(),
            egress::EngineCaps::UNKNOWN,
        ))),
        claimed_creates: std::sync::Mutex::new(HashMap::new()),
    };
    Lab {
        rt,
        engine,
        _dir: dir,
    }
}

impl Lab {
    /// A stopped sandbox with a file and a volume of its own. Returns it.
    async fn stopped(&self, name: &str) -> Box_ {
        self.rt.start(&spec(name)).await.unwrap();
        self.rt.stop(name).await.unwrap();
        let mut e = self.engine.lock().unwrap();
        let at = e.at(name).unwrap();
        e.boxes[at].files.insert("/root/notes".into());
        e.boxes[at].volumes = vec![("anon1".into(), "/data".into())];
        e.volumes.insert("anon1".into());
        e.boxes[at].clone()
    }

    fn fail(&self, verb: &'static str, after: usize, message: &'static str) {
        self.engine
            .lock()
            .unwrap()
            .fail
            .push((verb, after, 500, message));
    }

    /// The nft tables on the engine host, from the commands it was sent.
    fn tables(&self) -> BTreeSet<String> {
        let mut tables = BTreeSet::new();
        for line in self
            .engine
            .lock()
            .unwrap()
            .host
            .iter()
            .flat_map(|c| c.lines())
        {
            if let Some(t) = line.split("delete table inet ").nth(1) {
                tables.remove(t);
            } else if let Some(t) = line.strip_prefix("table inet ") {
                tables.insert(t.trim_end_matches(" {").to_string());
            }
        }
        tables
    }

    /// Only `was` is there, as it was, and nothing else was left behind.
    fn assert_untouched(&self, was: &Box_, what: &str) {
        let e = self.engine.lock().unwrap();
        let names: Vec<&str> = e.boxes.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, [was.name.as_str()], "{what}");
        assert_eq!(e.boxes[0].id, was.id, "{what}");
        assert_eq!(e.boxes[0].files, was.files, "{what}");
        assert_eq!(e.boxes[0].volumes, was.volumes, "{what}");
        assert!(e.volumes.contains("anon1"), "{what}");
        assert!(e.images.is_empty(), "{what}: {:?}", e.images);
        drop(e);
        assert_eq!(self.tables(), BTreeSet::from([table(was)]), "{what}");
    }
}

fn mac(b: &Box_) -> String {
    b.body["Labels"][egress::LABEL_MAC].as_str().unwrap().into()
}

fn table(b: &Box_) -> String {
    crate::egress::engine_table(&mac(b))
}

#[tokio::test]
async fn a_port_taken_while_stopped_moves_without_losing_files() {
    let l = lab();
    let old = l.stopped("rb-moves").await;
    // The kept container's port, then the first new one.
    l.fail("start", 0, TAKEN);
    l.fail("start", 0, TAKEN);
    l.rt.start(&again("rb-moves")).await.unwrap();
    let new = {
        let e = l.engine.lock().unwrap();
        assert_eq!(e.boxes.len(), 1, "{:?}", e.boxes);
        assert!(e.images.is_empty(), "the image is untagged: {:?}", e.images);
        assert!(e.volumes.contains("anon1"));
        e.named("rb-moves")
    };
    assert_ne!(new.id, old.id);
    assert_eq!(new.state, "running");
    assert_eq!(new.files, old.files);
    assert_eq!(new.volumes, old.volumes);
    // It is this home's sandbox, with rules of its own.
    let kept = egress::kept("rb-moves").unwrap().unwrap();
    assert_eq!(kept.mac, Some(mac(&new)));
    assert_eq!(kept.table, Some(table(&new)));
    assert_ne!(mac(&new), mac(&old));
    // The volume it took over goes with it.
    l.rt.delete("rb-moves").await.unwrap();
    let e = l.engine.lock().unwrap();
    assert!(e.boxes.is_empty());
    assert!(e.volumes.is_empty(), "{:?}", e.volumes);
}

#[tokio::test]
async fn a_new_port_keeps_the_published_ones() {
    let l = lab();
    let old = l.stopped("rb-ports").await;
    let mut more = again("rb-ports").port(9090);
    more.ports.retain(|p| *p != 8080);
    l.rt.start(&more).await.unwrap();
    let new = l.engine.lock().unwrap().named("rb-ports");
    assert_eq!(new.files, old.files);
    let ports = new.body["HostConfig"]["PortBindings"].as_object().unwrap();
    assert!(ports.contains_key("8080/tcp") && ports.contains_key("9090/tcp"));
}

#[tokio::test]
async fn a_failed_replacement_leaves_the_stopped_container_as_it_was() {
    for (n, (verb, after)) in [
        ("commit", 0),
        ("create", 0),
        // The kept container's start, then the new one's.
        ("start", 0),
        ("rename", 0),
        ("rename", 1),
    ]
    .into_iter()
    .enumerate()
    {
        let l = lab();
        let name = format!("rb-fails-{n}");
        let old = l.stopped(&name).await;
        let kept = egress::kept(&name).unwrap().unwrap();
        l.fail("start", 0, TAKEN);
        l.fail(verb, after, "no space left on device");
        let what = format!("{verb} {after}");
        let e = l.rt.start(&again(&name)).await.unwrap_err();
        assert!(e.to_string().contains("no space left"), "{what}: {e}");
        l.assert_untouched(&old, &what);
        assert_eq!(egress::kept(&name).unwrap(), Some(kept), "{what}");
        // And it starts once the engine is well again.
        l.rt.start(&again(&name)).await.unwrap();
        l.assert_untouched(&old, &what);
    }
}

#[tokio::test]
async fn ports_that_stay_taken_leave_the_stopped_container_as_it_was() {
    let l = lab();
    let old = l.stopped("rb-taken").await;
    for _ in 0..=PORT_CONFLICT_ATTEMPTS {
        l.fail("start", 0, TAKEN);
    }
    let e = l.rt.start(&again("rb-taken")).await.unwrap_err();
    assert!(is_port_conflict(&e.to_string()), "{e}");
    l.assert_untouched(&old, "taken");
}

#[tokio::test]
async fn a_container_started_meanwhile_is_not_replaced() {
    let l = lab();
    let old = l.stopped("rb-races").await;
    let kept = egress::kept("rb-races").unwrap().unwrap();
    assert_eq!(
        (kept.mac.clone(), kept.table.clone()),
        (Some(mac(&old)), Some(table(&old)))
    );
    let before = {
        let mut e = l.engine.lock().unwrap();
        e.also_start = Some(old.id.clone());
        e.host.len()
    };
    let e =
        l.rt.start(&again("rb-races").port(9090))
            .await
            .unwrap_err()
            .to_string();
    assert!(e.contains("left as it is"), "{e}");
    l.assert_untouched(&old, "races");
    // It runs, so its rules were never gone, not even for a moment.
    assert_eq!(egress::kept("rb-races").unwrap(), Some(kept));
    let e = l.engine.lock().unwrap();
    assert_eq!(e.named("rb-races").state, "running");
    let host = e.host[before..].join("\n");
    assert!(!host.contains(&table(&old)), "{host}");
    // The replacement had rules, and they went after it did.
    let [new] = e.gone.as_slice() else {
        panic!("{:?}", e.gone)
    };
    assert!(host.contains(&format!("\ntable inet {} {{", table(new))));
    let (_, after) = host.split_once(&format!("removed {}", new.id)).unwrap();
    assert!(after.contains(&format!("delete table inet {}", table(new))));
}

#[tokio::test]
async fn the_old_rules_go_after_the_old_container() {
    let l = lab();
    let old = l.stopped("rb-swaps").await;
    let before = l.engine.lock().unwrap().host.len();
    l.rt.start(&again("rb-swaps").port(9090)).await.unwrap();
    let new = l.engine.lock().unwrap().named("rb-swaps");
    assert_ne!(new.id, old.id);
    let kept = egress::kept("rb-swaps").unwrap().unwrap();
    assert_eq!(kept.mac, Some(mac(&new)));
    assert_eq!(kept.table, Some(table(&new)));
    assert_eq!(l.tables(), BTreeSet::from([table(&new)]));
    let host = l.engine.lock().unwrap().host[before..].join("\n");
    let (during, after) = host.split_once(&format!("removed {}", old.id)).unwrap();
    assert!(!during.contains(&table(&old)), "{during}");
    assert!(after.contains(&format!("delete table inet {}", table(&old))));
}

#[tokio::test]
async fn a_policy_set_during_a_replacement_is_kept_and_applied() {
    let l = lab();
    l.stopped("rb-policy").await;
    let policy = crate::egress::EgressPolicy {
        deny: vec!["192.0.2.0/24".into()],
        ..Default::default()
    };
    let was = egress::kept("rb-policy").unwrap().unwrap();
    let set = egress::Kept {
        policy: policy.clone(),
        network: Some(crate::network::NetworkSettings::with_lists(
            was.network.clone(),
            &policy,
        )),
        ..was
    };
    l.engine.lock().unwrap().policy_set = Some(("rb-policy".into(), set.clone()));
    l.rt.start(&again("rb-policy").port(9090)).await.unwrap();
    let new = l.engine.lock().unwrap().named("rb-policy");
    let now = egress::kept("rb-policy").unwrap().unwrap();
    assert_eq!((&now.policy, &now.network), (&set.policy, &set.network));
    assert_eq!(now.mac, Some(mac(&new)));
    assert_eq!(now.table, Some(table(&new)));
    assert_eq!(l.tables(), BTreeSet::from([table(&new)]));
    let e = l.engine.lock().unwrap();
    let last = e.host.iter().rfind(|c| c.contains(&table(&new))).unwrap();
    assert!(last.contains("192.0.2.0/24"), "{last}");
}

#[tokio::test]
async fn a_cancelled_replacement_leaves_the_stopped_container_as_it_was() {
    let l = lab();
    let old = l.stopped("rb-cancel").await;
    l.engine.lock().unwrap().hang = Some("start");
    let more = again("rb-cancel").port(9090);
    let r = tokio::time::timeout(Duration::from_secs(1), l.rt.start(&more)).await;
    assert!(r.is_err(), "the engine never answered the start");
    assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
    l.assert_untouched(&old, "cancelled");
}

#[tokio::test]
async fn a_fork_that_cannot_be_given_its_ports_is_kept() {
    let l = lab();
    l.stopped("rb-source").await;
    l.rt.fork("rb-source", "rb-fork").await.unwrap();
    let fork = l.engine.lock().unwrap().named("rb-fork");
    assert!(fork.files.contains("/root/notes"));
    for (verb, after) in [("create", 0), ("rename", 0), ("rename", 1)] {
        l.fail(verb, after, "no space left on device");
        l.rt.start(&again("rb-fork").port(9090)).await.unwrap_err();
        let e = l.engine.lock().unwrap();
        assert_eq!(e.boxes.len(), 2, "{verb} {after}: {:?}", e.boxes);
        assert_eq!(e.named("rb-fork").id, fork.id, "{verb} {after}");
    }
    l.rt.start(&again("rb-fork").port(9090)).await.unwrap();
    let e = l.engine.lock().unwrap();
    assert_eq!(e.boxes.len(), 2);
    assert_eq!(e.named("rb-fork").files, fork.files);
    assert_eq!(e.named("rb-fork").state, "running");
}

#[tokio::test]
async fn containers_that_had_one_name_have_rules_of_their_own() {
    let l = lab();
    let member = "cua-pool-shared-name";
    let pooled = spec(member).label(LABEL_POOL, "true");
    l.rt.start(&pooled).await.unwrap();
    l.rt.claim(member, "eg-claimed", &ClaimIdentity::default())
        .await
        .unwrap();
    // The name is free again, and used again.
    l.rt.start(&pooled).await.unwrap();
    let (claimed, second) = {
        let e = l.engine.lock().unwrap();
        (e.named("eg-claimed"), e.named(member))
    };
    assert_ne!(mac(&claimed), mac(&second));
    let record = |n: &str| egress::kept(n).unwrap().unwrap();
    assert_eq!(record("eg-claimed").table, Some(table(&claimed)));
    assert_eq!(record(member).table, Some(table(&second)));

    // The claimed one goes with its rules, and only them.
    let kept = record(member);
    l.engine.lock().unwrap().host.clear();
    l.rt.delete("eg-claimed").await.unwrap();
    let host = l.engine.lock().unwrap().host.join("\n");
    let removed = |t: &str| host.contains(&format!("delete table inet {t}"));
    assert!(removed(&table(&claimed)), "{host}");
    assert!(!host.contains(&table(&second)), "{host}");
    assert_eq!(egress::kept(member).unwrap(), Some(kept));
    assert_eq!(egress::kept("eg-claimed").unwrap(), None);
}

#[tokio::test]
async fn a_delete_spares_the_rules_of_the_next_container_of_its_name() {
    let l = lab();
    l.rt.start(&spec("eg-reused")).await.unwrap();
    let old = l.engine.lock().unwrap().named("eg-reused");
    let next = egress::Kept {
        policy: crate::egress::EgressPolicy {
            deny: vec!["192.0.2.0/24".into()],
            ..Default::default()
        },
        mac: Some("02:00:00:00:00:77".into()),
        table: Some("cua_egress_next".into()),
        ..Default::default()
    };
    {
        let mut e = l.engine.lock().unwrap();
        e.name_taken_by = Some(next.clone());
        e.host.clear();
    }
    l.rt.delete("eg-reused").await.unwrap();
    let host = l.engine.lock().unwrap().host.join("\n");
    assert!(host.contains(&table(&old)), "{host}");
    assert!(!host.contains("cua_egress_next"), "{host}");
    assert_eq!(egress::kept("eg-reused").unwrap(), Some(next));
    egress::forget("eg-reused");
}

#[tokio::test]
async fn a_fork_that_loses_its_name_leaves_the_winners_record() {
    let l = lab();
    l.stopped("eg-source").await;
    let winner = egress::Kept {
        tree: Some("winner".into()),
        ..Default::default()
    };
    egress::keep("eg-fork", &winner).unwrap();
    l.engine
        .lock()
        .unwrap()
        .fail
        .push(("create", 0, 409, "name in use"));
    let r = l.rt.fork("eg-source", "eg-fork").await;
    assert!(matches!(r, Err(VmmError::AlreadyExists(_))), "{r:?}");
    assert_eq!(egress::kept("eg-fork").unwrap(), Some(winner));
    egress::forget("eg-fork");
}

#[test]
fn binds_and_volumes_are_carried_once() {
    let i: ContainerInspectResponse = serde_json::from_value(json!({
        "Config": {"Labels": {"ai.cua.volumes": "v1,gone"}},
        "HostConfig": {"Binds": [
            "/src:/work", "C:\\jobs:/jobs:ro", "/old:/mine",
            "/var/lib/cua/resolv/box.conf:/etc/resolv.conf",
        ]},
        "Mounts": [
            {"Type": "bind", "Source": "/src", "Destination": "/work", "RW": true},
            {"Type": "volume", "Name": "v1", "Destination": "/data", "RW": true},
            {"Type": "volume", "Name": "v2", "Destination": "/ro", "RW": false},
            {"Type": "volume", "Name": "v3", "Destination": "/mine", "RW": true},
        ],
    }))
    .unwrap();
    let c = Carried::of(&i, "box.new.1".into());
    assert_eq!(c.resolv_key.as_deref(), Some("box"));
    let mut body = ContainerCreateBody {
        host_config: Some(HostConfig {
            binds: Some(vec!["/new:/mine".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    c.apply(&mut body);
    let hc = body.host_config.unwrap();
    assert_eq!(
        hc.binds.unwrap(),
        ["/new:/mine", "/src:/work", "C:\\jobs:/jobs:ro"]
    );
    let mounts: Vec<_> = hc
        .mounts
        .unwrap()
        .into_iter()
        .map(|m| (m.source.unwrap(), m.target.unwrap(), m.read_only.unwrap()))
        .collect();
    assert_eq!(
        mounts,
        [
            ("v1".into(), "/data".into(), false),
            ("v2".into(), "/ro".to_string(), true)
        ]
    );
    assert_eq!(body.labels.unwrap()[LABEL_VOLUMES], "v1,v2");
    // Only what is labelled and mounted is removed with a container.
    assert_eq!(carried_volumes(&i), ["v1"]);
}

/// What a golden checkpoint is recorded from runs the Space's own command: it
/// boots under the Space's network rules, apart from its tree, and leaves
/// nothing behind.
#[tokio::test]
async fn a_golden_container_runs_under_the_spaces_network_rules() {
    let mut l = lab();
    l.rt.cfg.keep_files = false;
    l.rt.oci_runtime = Mutex::new(Some("runsc".into()));
    l.rt.snap = tokio::sync::OnceCell::new_with(Some(snapshot::Support {
        memory: Ok(()),
        store: "/store".into(),
        runsc: "r1".into(),
    }));
    let mut s = spec("golden-src").label(LABEL_KIND, "build");
    s.container_runtime = Some("runsc".into());
    s.command = Some(vec!["fetch".into()]);
    s.network = Some(crate::network::NetworkSettings::none());
    s.tree = Some("family".into());
    // Never ready: the recording ends as soon as it has booted.
    s.ready_timeout = Duration::ZERO;
    let plan = snapshot::GoldenPlan {
        key: "rules".into(),
        image_id: "sha256:image".into(),
        ready_port: 1,
        record: None,
    };
    l.rt.spawn_golden(&s, "alpine:3.20", plan).await;
    let name = "cua-golden-rules";
    let made = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let gone = l.engine.lock().unwrap().gone.first().cloned();
            if let Some(b) = gone {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the golden container was made and removed");
    assert_eq!((made.name.as_str(), made.runs), (name, 1));
    assert_eq!(made.body["Entrypoint"], json!(["fetch"]));
    let own = egress::tree_network(&home_tag(), name);
    let on: Vec<&String> = made.body["NetworkingConfig"]["EndpointsConfig"]
        .as_object()
        .expect("a network of its own")
        .keys()
        .collect();
    assert_eq!(on, [&own]);
    assert_eq!(made.body["HostConfig"]["CapDrop"], json!(["NET_RAW"]));
    let labels = &made.body["Labels"];
    assert_eq!(labels[LABEL_KIND], "golden");
    assert!(labels.get(LABEL_SANDBOX).is_none() && labels.get(LABEL_BACKEND).is_none());
    // Its rules were on the engine host while it ran, and went after it.
    let rules = format!("table inet {}", table(&made));
    let removed = format!("delete {rules}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !l.tables().is_empty() || egress::kept(name).unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("its rules and record are removed");
    let host = l.engine.lock().unwrap().host.clone();
    let end = host
        .iter()
        .position(|c| *c == format!("removed {}", made.id))
        .unwrap();
    assert!(host[..end].iter().any(|c| c.contains(&rules)), "{host:?}");
    assert!(host[end..].iter().any(|c| c.contains(&removed)), "{host:?}");
}

/// A checkpoint recorded under other network rules is not this Space's.
#[test]
fn a_golden_checkpoint_is_keyed_by_the_network_rules() {
    use crate::network::NetworkSettings;
    let key = |policy: &EgressPolicy, network: Option<NetworkSettings>| {
        snapshot::golden_key(
            "sha256:x",
            2,
            2048,
            &[],
            &[],
            &BTreeMap::new(),
            None,
            "r1",
            policy,
            network.as_ref(),
        )
    };
    let open = EgressPolicy::default();
    let deny = EgressPolicy {
        deny: vec!["all".into()],
        ..Default::default()
    };
    let none = NetworkSettings::none();
    let widened = NetworkSettings {
        widened_by: Some("user@2026-01-01T00:00:00Z".into()),
        ..none.clone()
    };
    assert_ne!(key(&open, None), key(&deny, None));
    assert_ne!(key(&open, None), key(&open, Some(none.clone())));
    assert_eq!(key(&open, Some(none)), key(&open, Some(widened)));
}

/// Where the egress record of sandbox `name` is.
fn record_file(name: &str) -> std::path::PathBuf {
    crate::host::cua_home()
        .join("docker/egress")
        .join(format!("{name}.json"))
}

/// Cuts the egress record of `name` off, as a power loss may. Returns what is
/// left of it.
fn cut_record(name: &str) -> Vec<u8> {
    let whole = std::fs::read(record_file(name)).unwrap();
    let cut = whole[..whole.len() / 2].to_vec();
    std::fs::write(record_file(name), &cut).unwrap();
    cut
}

#[tokio::test]
async fn a_damaged_network_record_never_opens_the_network() {
    let l = lab();
    let name = "eg-damaged";
    l.stopped(name).await;
    let none = crate::network::NetworkSettings::none();
    l.rt.set_network(name, &none).await.unwrap();
    let cut = cut_record(name);
    let runs = l.engine.lock().unwrap().named(name).runs;
    for what in ["cut off", "empty"] {
        if what == "empty" {
            std::fs::write(record_file(name), b"").unwrap();
        }
        let left = std::fs::read(record_file(name)).unwrap();
        let e = l.rt.start(&again(name)).await.expect_err(what).to_string();
        assert!(e.contains("eg-damaged.json"), "{what}: {e}");
        l.rt.resume(name).await.expect_err(what);
        let policy = EgressPolicy::default();
        l.rt.set_egress(name, &policy).await.expect_err(what);
        assert_eq!(l.engine.lock().unwrap().named(name).runs, runs, "{what}");
        assert_eq!(std::fs::read(record_file(name)).unwrap(), left, "{what}");
    }
    // Neither do its copies.
    std::fs::write(record_file(name), &cut).unwrap();
    l.rt.fork(name, "eg-damaged-fork").await.unwrap_err();
    l.rt.checkpoint(name, "eg-damaged-ck").await.unwrap_err();
    assert_eq!(l.engine.lock().unwrap().boxes.len(), 1);
    // Given its settings again, it starts with them.
    l.rt.set_network(name, &none).await.unwrap();
    l.rt.start(&again(name)).await.unwrap();
    let kept: Value = serde_json::from_slice(&std::fs::read(record_file(name)).unwrap()).unwrap();
    assert_eq!(kept["network"], serde_json::to_value(&none).unwrap());
}

#[tokio::test]
async fn a_checkpoint_whose_network_record_is_damaged_is_not_forked() {
    let l = lab();
    l.stopped("eg-ck-box").await;
    l.rt.checkpoint("eg-ck-box", "eg-ck").await.unwrap();
    std::fs::write(record_file("checkpoints/eg-ck"), b"{").unwrap();
    l.rt.fork("eg-ck", "eg-ck-fork").await.unwrap_err();
    assert_eq!(l.engine.lock().unwrap().boxes.len(), 1);
}

#[tokio::test]
async fn a_member_with_a_damaged_network_record_is_not_claimed() {
    let l = lab();
    let member = "cua-pool-damaged";
    let pooled = spec(member).label(LABEL_POOL, "true");
    l.rt.start(&pooled).await.unwrap();
    cut_record(member);
    let who = ClaimIdentity::default();
    l.rt.claim(member, "eg-not-claimed", &who)
        .await
        .unwrap_err();
    assert!(l.engine.lock().unwrap().at("eg-not-claimed").is_none());
    assert!(l.engine.lock().unwrap().at(member).is_some());
}

#[tokio::test]
async fn a_damaged_network_record_goes_with_its_container() {
    let l = lab();
    l.stopped("eg-damaged-gone").await;
    cut_record("eg-damaged-gone");
    l.rt.delete("eg-damaged-gone").await.unwrap();
    assert!(!record_file("eg-damaged-gone").exists());
    assert!(l.engine.lock().unwrap().boxes.is_empty());
    assert_eq!(l.tables(), BTreeSet::new());
}

#[tokio::test]
async fn a_memory_checkpoint_outlives_its_forks_that_have_not_started() {
    let l = lab();
    *l.rt.oci_runtime.lock().await = Some("runsc".into());
    let gvisor = snapshot::Support {
        memory: Ok(()),
        store: "/var/lib/cua/ckpt".into(),
        runsc: "runsc".into(),
    };
    l.rt.snap.set(gvisor).unwrap();
    let dir = "/var/lib/cua/ckpt/pf-ck";
    let rec: snapshot::SnapRecord = serde_json::from_value(json!({
        "name": "pf-ck", "dir": dir, "engine": l.rt.endpoint.uri,
        "image_id": "sha256:image", "env": [], "cpus": 1, "memory_mb": 512, "created": 0,
    }))
    .unwrap();
    snapshot::write_record("checkpoints", &rec).unwrap();
    l.rt.fork("pf-ck", "pf-fork").await.unwrap();
    let removed = || {
        let e = l.engine.lock().unwrap();
        e.host
            .iter()
            .any(|c| c.contains("cua rm") && c.contains(dir))
    };
    let e = l.rt.delete_checkpoint("pf-ck").await.unwrap_err();
    assert!(e.to_string().contains("pf-fork"), "{e}");
    assert!(!removed());
    assert!(snapshot::read_record("checkpoints", "pf-ck").is_some());
    // Started, it has its own memory and files: the checkpoint may go.
    {
        let mut e = l.engine.lock().unwrap();
        let at = e.at("pf-fork").unwrap();
        e.boxes[at].runs = 1;
    }
    l.rt.delete_checkpoint("pf-ck").await.unwrap();
    assert!(removed());
    assert!(snapshot::read_record("checkpoints", "pf-ck").is_none());
}
