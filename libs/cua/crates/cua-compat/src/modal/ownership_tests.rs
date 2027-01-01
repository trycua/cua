//! What a key may reach, what survives an abandoned request, and what ends
//! with the thing it belongs to: over mock Spaces, on the handlers.

use super::api::Api;
use super::containers::{ContainerHandle, ContainerRuntime, ContainerSpec, LogSink};
use super::db::{AppRec, ClassRec, FunctionRec, MountRec, SecretRec, now_s};
use super::functions::{ContainerInfo, enc};
use super::image::{Built, ImageRec, Spec, Status};
use super::pb::api::{self as pb, modal_client_server::ModalClient};
use super::pb::tcr;
use super::router::{Router_, TaskClaim};
use super::sandbox::{SandboxRec, SbState, status};
use super::volsync::VolSync;
use super::{Caller, Modal};
use crate::auth::KeyEntry;
use crate::backend::mock::MockBackend;
use crate::backend::{Backend, CreateSpec, Identity, Placement, Source};
use base64::Engine;
use prost::Message;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tcr::task_command_router_server::TaskCommandRouter;
use tonic::Request;

fn caller(key: &str) -> Caller {
    let k = KeyEntry {
        key: key.into(),
        label: String::new(),
        daemon: None,
        token: None,
    };
    Caller(k, false)
}

fn req<T>(c: &Caller, msg: T) -> Request<T> {
    let mut r = Request::new(msg);
    r.extensions_mut().insert(c.clone());
    r
}

/// A request a Function container makes with its task token.
fn from_task<T>(c: &Caller, task: &str, msg: T) -> Request<T> {
    let mut r = req(c, msg);
    r.extensions_mut().insert(TaskClaim(task.into()));
    r
}

struct Fx {
    m: Arc<Modal>,
    mock: Arc<MockBackend>,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fx {
    let mock = Arc::new(MockBackend::new());
    let (mut m, _dir) = Modal::for_tests(mock.clone()).unwrap();
    let x = Arc::get_mut(&mut m).expect("not shared yet");
    x.cfg.dry_run_builds = true;
    x.cfg.skip_runtime_layer = true;
    Fx { m, mock, _dir }
}

impl Fx {
    fn api(&self) -> Api {
        Api(self.m.clone())
    }

    fn app(&self, c: &Caller, id: &str) {
        let a = AppRec {
            id: id.into(),
            key_id: c.key_id(),
            name: None,
            environment: "main".into(),
            description: String::new(),
            created_at: now_s(),
            ephemeral: false,
            stopped: false,
            tags: Default::default(),
            heartbeat_at: 0.0,
            function_ids: Default::default(),
            class_ids: Default::default(),
            deployed_at: 0.0,
            deployment_version: 0,
        };
        self.m.db.write(|d| d.apps.insert(id.into(), a));
    }

    fn image(&self, c: &Caller, id: &str, status: Status, commands: &[&str]) {
        let spec = Spec {
            commands: commands.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let i = ImageRec {
            id: id.into(),
            key_id: c.key_id(),
            created_at: now_s(),
            hash: format!("{:0<64}", id.replace('-', "")),
            built: (status == Status::Built).then(|| Built {
                image: Some("ghcr.io/trycua/linux:24.04".into()),
                ..Default::default()
            }),
            spec,
            status,
            tags: Default::default(),
            expires_at: None,
        };
        self.m.db.write(|d| d.images.insert(id.into(), i));
    }

    fn function(&self, c: &Caller, id: &str, app: &str) {
        let def = pb::Function {
            image_id: "im-1".into(),
            concurrency_limit: 1,
            ..Default::default()
        };
        let f = FunctionRec {
            id: id.into(),
            key_id: c.key_id(),
            app_id: app.into(),
            name: "f".into(),
            created: true,
            definition: enc(&def),
            data: String::new(),
            created_at: now_s(),
            base_function_id: None,
            bound_params: None,
            min_containers: None,
            max_containers: None,
            buffer_containers: None,
            scaledown_window: None,
        };
        self.m.db.write(|d| d.functions.insert(id.into(), f));
    }

    fn secret(&self, c: &Caller, id: &str) {
        let s = SecretRec {
            id: id.into(),
            key_id: c.key_id(),
            name: None,
            environment: "main".into(),
            created_at: now_s(),
            app_id: None,
            env: [("TOKEN".to_string(), "hidden".to_string())].into(),
        };
        self.m.db.write(|d| d.secrets.insert(id.into(), s));
    }

    /// A call with one input, as the client makes it.
    fn call(&self, c: &Caller, function: &str) -> String {
        let f = self.m.function(function).unwrap();
        let call = self.m.new_call(c, &f, 0);
        let one = pb::FunctionPutInputsItem::default();
        self.m.add_inputs(c, function, &call, &[one]).unwrap();
        call
    }

    fn container(&self, function: &str, task: &str) {
        let now = tokio::time::Instant::now();
        let info = ContainerInfo {
            task_id: task.into(),
            started_at: now,
            ready: true,
            running_inputs: 0,
            last_busy: now,
            stop: false,
            cancel: Vec::new(),
            terminate_on_cancel: false,
            space: None,
        };
        let mut g = self.m.fns.lock().unwrap();
        let q = g.queues.entry(function.into()).or_default();
        q.containers.insert(task.into(), info);
    }

    /// A sandbox record in `state` with its Space `modal-<id>`.
    async fn sandbox(&self, c: &Caller, id: &str, state: SbState, timeout_secs: u32) {
        let def = pb::Sandbox {
            timeout_secs,
            ..Default::default()
        };
        let name = format!("modal-{id}");
        let spec = CreateSpec {
            name: name.clone(),
            source: Source::Image(None),
            env: Default::default(),
            internet: true,
            place: Placement::default(),
        };
        self.mock.create(&Identity::default(), spec).await.unwrap();
        let rec = SandboxRec {
            id: id.into(),
            key_id: c.key_id(),
            identity_daemon: None,
            identity_token: None,
            app_id: "ap-1".into(),
            name: None,
            tags: Default::default(),
            created_at: now_s(),
            image_id: "im-1".into(),
            task_id: format!("ta-{id}"),
            cua_name: Some(name),
            state,
            started_at: if state == SbState::Running {
                now_s()
            } else {
                0.0
            },
            finished_at: 0.0,
            result: None,
            definition: base64::engine::general_purpose::STANDARD.encode(def.encode_to_vec()),
            env: Default::default(),
            error: None,
            tunnels: Vec::new(),
            restored: false,
            v2: false,
            exit_snapshot: None,
            exit_snapshot_error: None,
            bucket_credentials: Default::default(),
        };
        self.m.db.write(|d| d.sandboxes.insert(id.into(), rec));
    }
}

/// Waits up to five seconds for `f`.
async fn eventually(what: &str, mut f: impl AsyncFnMut() -> bool) {
    for _ in 0..250 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

#[test]
fn a_timeout_that_is_no_number_is_no_wait() {
    assert_eq!(super::api::secs(f32::NAN), Duration::ZERO);
    assert_eq!(super::api::secs(-1.0), Duration::ZERO);
    assert_eq!(super::api::secs(f32::INFINITY), Duration::from_secs(600));
}

// ---- sandboxes ----------------------------------------------------------------

/// Terminating a sandbox whose Space is still being made ends it: it does not
/// come back to life, and its Space goes.
#[tokio::test]
async fn a_sandbox_ended_while_it_is_made_stays_ended() {
    let x = fixture();
    let c = caller("modal_test");
    x.app(&c, "ap-1");
    x.image(&c, "im-1", Status::Built, &[]);
    x.mock.create_delay_ms.store(300, Ordering::SeqCst);
    let def = pb::Sandbox {
        image_id: "im-1".into(),
        ..Default::default()
    };
    let rec =
        x.m.create_sandbox(
            &c,
            "ap-1",
            def,
            Default::default(),
            false,
            Default::default(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    x.m.terminate(&rec.id).await;
    eventually("the Space is deleted", async || {
        !x.mock.deleted.lock().await.is_empty()
    })
    .await;
    let end = x.m.sandbox(&rec.id).unwrap();
    assert_eq!(end.state, SbState::Finished);
    assert_eq!(end.result.unwrap().status, status::TERMINATED);
    assert!(x.mock.names().await.is_empty());
}

/// A client that hangs up during `terminate` leaves no Space behind.
#[tokio::test]
async fn an_abandoned_terminate_still_deletes_the_space() {
    let x = fixture();
    let c = caller("modal_test");
    x.sandbox(&c, "sb-1", SbState::Running, 60).await;
    let busy = x.m.live.volsyncs.lock().await;
    let left = tokio::time::timeout(Duration::from_millis(50), x.m.terminate("sb-1")).await;
    assert!(left.is_err(), "the test holds it up");
    drop(busy);
    eventually("the Space is deleted", async || {
        x.mock.names().await.is_empty()
    })
    .await;
}

/// After a restart a sandbox has the rest of its lifetime, not a new one,
/// also when its guest does not answer.
#[tokio::test]
async fn a_restart_does_not_renew_a_sandbox_timeout() {
    let x = fixture();
    let c = caller("modal_test");
    for id in ["sb-1", "sb-2"] {
        x.sandbox(&c, id, SbState::Running, 60).await;
        x.m.update_sandbox(id, |s| s.started_at = now_s() - 61.0);
    }
    let who = Identity::default();
    x.mock.suspend(&who, "modal-sb-2").await.unwrap();
    x.m.reconcile().await;
    for id in ["sb-1", "sb-2"] {
        eventually("it timed out", async || {
            let r = x.m.sandbox(id).unwrap().result;
            r.is_some_and(|r| r.status == status::TIMEOUT)
        })
        .await;
    }
}

/// A sandbox the restart caught half made has nobody to finish it.
#[tokio::test]
async fn a_half_made_sandbox_ends_at_the_restart() {
    let x = fixture();
    let c = caller("modal_test");
    x.sandbox(&c, "sb-1", SbState::Scheduling, 60).await;
    x.m.reconcile().await;
    assert_eq!(x.m.sandbox("sb-1").unwrap().state, SbState::Finished);
    assert!(x.mock.names().await.is_empty());
}

/// A retried exec start, sent while the first is still starting, runs the
/// command once; one the client gave up on is still there to be found.
#[tokio::test]
async fn an_exec_starts_once() {
    let x = fixture();
    let c = caller("modal_test");
    x.sandbox(&c, "sb-1", SbState::Running, 60).await;
    let r = Router_(x.m.clone());
    let start = |exec: &str| {
        let msg = tcr::TaskExecStartRequest {
            task_id: "ta-sb-1".into(),
            exec_id: exec.into(),
            command_args: vec!["sleep".into(), "12345".into()],
            ..Default::default()
        };
        r.task_exec_start(from_task(&c, "ta-sb-1", msg))
    };
    let (a, b) = tokio::join!(start("e1"), start("e1"));
    a.unwrap();
    b.unwrap();
    let state = x.mock.state("modal-sb-1").await.unwrap();
    let sleeps = || {
        let all = state.started_processes();
        all.iter()
            .filter(|p| format!("{p:?}").contains("12345"))
            .count()
    };
    assert_eq!(sleeps(), 1);

    let _ = tokio::time::timeout(Duration::from_micros(1), start("e2")).await;
    let key = ("ta-sb-1".to_string(), "e2".to_string());
    eventually("the exec is recorded", async || {
        x.m.live.execs.lock().await.contains_key(&key)
    })
    .await;
    assert_eq!(sleeps(), 2);
}

// ---- volumes -------------------------------------------------------------------

async fn volume(x: &Fx, c: &Caller, name: &str, env: &str) -> Result<String, tonic::Status> {
    let q = pb::VolumeGetOrCreateRequest {
        deployment_name: name.into(),
        environment_name: env.into(),
        object_creation_type: pb::ObjectCreationType::CreateIfMissing as i32,
        ..Default::default()
    };
    let r = x.api().h_volume_get_or_create(req(c, q)).await?;
    Ok(r.into_inner().volume_id)
}

/// A file written again is downloaded as it is now, not as an earlier
/// download within the same minute found it.
#[tokio::test]
async fn a_volume_download_is_of_the_file_as_it_is_now() {
    use tower::ServiceExt;
    let x = fixture();
    let c = caller("modal_test");
    let id = volume(&x, &c, "data", "main").await.unwrap();
    let key = Modal::vol_key(&x.m.volume_of(&c, &id).unwrap(), "f");
    for text in ["first", "the second, longer one"] {
        x.mock
            .volume_write(&Identity::default(), &key, text.into())
            .await
            .unwrap();
        let q = pb::VolumeGetFile2Request {
            volume_id: id.clone(),
            path: "f".into(),
            ..Default::default()
        };
        let r = x.api().h_volume_get_file2(req(&c, q)).await.unwrap();
        let r = r.into_inner();
        assert_eq!(r.size, text.len() as u64);
        let path = r.get_urls[0].strip_prefix(&x.m.cfg.api_url).unwrap();
        let get = http::Request::get(path).body(axum::body::Body::empty());
        let got = x.m.router().oneshot(get.unwrap()).await.unwrap();
        let got = axum::body::to_bytes(got.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(got, text.as_bytes());
    }
}

/// Volumes of one name in two environments, or made after a rename, are
/// different volumes: deleting one leaves the files of the other.
#[tokio::test]
async fn volumes_do_not_share_a_folder() {
    let x = fixture();
    let c = caller("modal_test");
    let a = volume(&x, &c, "data", "main").await.unwrap();
    let b = volume(&x, &c, "data", "dev").await.unwrap();
    let rename = pb::VolumeRenameRequest {
        volume_id: a.clone(),
        name: "old".into(),
    };
    x.api().h_volume_rename(req(&c, rename)).await.unwrap();
    let n = volume(&x, &c, "data", "main").await.unwrap();
    let who = Identity::default();
    for id in [&a, &b, &n] {
        let v = x.m.volume_of(&c, id).unwrap();
        let key = Modal::vol_key(&v, "f");
        x.mock
            .volume_write(&who, &key, id.clone().into_bytes())
            .await
            .unwrap();
    }
    let gone = pb::VolumeDeleteRequest {
        volume_id: b,
        ..Default::default()
    };
    x.api().h_volume_delete(req(&c, gone)).await.unwrap();
    for id in [&a, &n] {
        let v = x.m.volume_of(&c, id).unwrap();
        let data = x.m.vol_read(&c, &v, "f").await.unwrap();
        assert_eq!(data, id.as_bytes(), "its own file");
    }
    assert_eq!(volume(&x, &c, "data", "main").await.unwrap(), n);
}

#[tokio::test]
async fn a_volume_name_is_no_path() {
    let x = fixture();
    let c = caller("modal_test");
    for bad in ["a/b", "..", "../public", "a b", &"x".repeat(65)] {
        let e = volume(&x, &c, bad, "main").await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::InvalidArgument, "{bad}");
    }
}

/// A mount at `/vol` whose guest lists its files; `partial` breaks the
/// listing off after the first file.
async fn synced(x: &Fx, partial: Arc<std::sync::atomic::AtomicBool>) -> Arc<VolSync> {
    let c = caller("modal_test");
    x.sandbox(&c, "sb-1", SbState::Running, 60).await;
    let state = x.mock.state("modal-sb-1").await.unwrap();
    *state.script_handler.lock().unwrap() = Some(Arc::new(move |s, _| {
        let line = s
            .started_processes()
            .last()?
            .config
            .as_ref()?
            .args
            .join(" ");
        if line == "/vol/b" {
            return None; // `rm /vol/b`, which the mock does
        }
        if line.contains("find ") {
            let mut out = String::new();
            let broken = partial.load(Ordering::SeqCst);
            let mut files = s.files();
            files.retain(|(p, _)| p.starts_with("/vol/"));
            files.sort();
            files.truncate(if broken { 1 } else { files.len() });
            for (p, d) in files {
                out.push_str(&format!("{}\t1.0\t{}\0", d.len(), &p[5..]));
            }
            // What the script's own handling makes of a failing `find`.
            let code = i32::from(broken && !line.contains("|| true"));
            return Some((code, out.into_bytes(), vec![]));
        }
        if line.contains("tar -xf") {
            // The guest changes a file while the volume's are unpacked.
            s.put_file("/vol/a", b"changed meanwhile".to_vec());
            s.put_file("/vol/new", b"n".to_vec());
        }
        Some((0, vec![], vec![]))
    }));
    let who = Identity::default();
    let client = x.mock.spacesd(&who, "modal-sb-1").await.unwrap();
    let s = VolSync::new(who, x.mock.clone(), client, "cua".into());
    s.add("/vol", "modal-volumes/v", false).await.unwrap();
    state.put_file("/vol/a", b"a".to_vec());
    state.put_file("/vol/b", b"b".to_vec());
    s.push().await;
    assert_eq!(x.mock.volume.lock().await.len(), 2);
    s
}

/// A listing that fails halfway deletes nothing from the volume.
#[tokio::test]
async fn a_failed_listing_does_not_delete_the_volumes_files() {
    let x = fixture();
    let partial = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = synced(&x, partial.clone()).await;
    partial.store(true, Ordering::SeqCst);
    s.push().await;
    let kept = x.mock.volume.lock().await.contains_key("modal-volumes/v/b");
    assert!(kept, "a file the listing did not reach was deleted");
    // A file that is really gone is deleted.
    partial.store(false, Ordering::SeqCst);
    let who = Identity::default();
    let client = x.mock.spacesd(&who, "modal-sb-1").await.unwrap();
    let rm = cua_spacesd_client::Command::new("rm").arg("/vol/b");
    assert!(client.run(rm).await.unwrap().success());
    s.push().await;
    assert!(!x.mock.volume.lock().await.contains_key("modal-volumes/v/b"));
}

/// A file pushed from here and then committed by another container is fetched
/// by `reload`, its size the same or not; one nobody changed is not.
#[tokio::test]
async fn a_reload_fetches_what_another_container_committed_over_a_push() {
    let x = fixture();
    let s = synced(&x, Default::default()).await;
    let state = x.mock.state("modal-sb-1").await.unwrap();
    let unpacked = || {
        let changed = |(p, d): &(String, Vec<u8>)| p == "/vol/a" && d == b"changed meanwhile";
        state.files().iter().any(changed)
    };
    s.reload().await.unwrap();
    assert!(!unpacked(), "fetched what was just pushed");
    state.put_file("/vol/b", b"B2".to_vec());
    s.push().await;
    let who = Identity::default();
    x.mock
        .volume_write(&who, "modal-volumes/v/b", b"B3".to_vec())
        .await
        .unwrap();
    s.reload().await.unwrap();
    assert!(unpacked(), "the other container's commit was not fetched");
}

/// A volume whose files could not all be deleted stays: its folder is not
/// free for the next volume of that name, another key's even.
#[tokio::test]
async fn a_volume_that_could_not_be_emptied_is_kept() {
    let x = fixture();
    let (a, b) = (caller("modal_a"), caller("modal_b"));
    let id = volume(&x, &a, "data", "main").await.unwrap();
    let store = x.m.db.read(|d| d.volumes[&id].store.clone());
    let file = format!("modal-volumes/{store}/secret");
    let who = Identity::default();
    x.mock
        .volume_write(&who, &file, b"s".to_vec())
        .await
        .unwrap();
    x.mock.volume_delete_fails.store(true, Ordering::SeqCst);
    let gone = || pb::VolumeDeleteRequest {
        volume_id: id.clone(),
        ..Default::default()
    };
    assert!(x.api().h_volume_delete(req(&a, gone())).await.is_err());
    let other = volume(&x, &b, "data", "main").await.unwrap();
    let theirs = x.m.db.read(|d| d.volumes[&other].store.clone());
    assert_ne!(theirs, store, "another key's volume got the files");
    x.mock.volume_delete_fails.store(false, Ordering::SeqCst);
    x.api().h_volume_delete(req(&a, gone())).await.unwrap();
    assert!(!x.mock.volume.lock().await.contains_key(&file));
}

/// Ephemeral objects outlive the 300 s between their client's heartbeats, and
/// are deleted, the volume's files too, when those stop.
#[tokio::test]
async fn ephemeral_objects_last_as_long_as_their_client() {
    let x = fixture();
    let c = caller("modal_test");
    let kind = pb::ObjectCreationType::Ephemeral as i32;
    let v = pb::VolumeGetOrCreateRequest {
        object_creation_type: kind,
        ..Default::default()
    };
    let v = x.api().h_volume_get_or_create(req(&c, v)).await.unwrap();
    let v = v.into_inner().volume_id;
    let q = pb::DictGetOrCreateRequest {
        object_creation_type: kind,
        ..Default::default()
    };
    let dict = x.api().h_dict_get_or_create(req(&c, q)).await.unwrap();
    let dict = dict.into_inner().dict_id;
    let q = pb::QueueGetOrCreateRequest {
        object_creation_type: kind,
        ..Default::default()
    };
    let queue = x.api().h_queue_get_or_create(req(&c, q)).await.unwrap();
    let queue = queue.into_inner().queue_id;
    let last_seen = |ago: f64| {
        x.m.db.write(|d| {
            let at = now_s() - ago;
            d.volumes.get_mut(&v).unwrap().heartbeat_at = at;
            d.dicts.get_mut(&dict).unwrap().heartbeat_at = at;
            d.queues.get_mut(&queue).unwrap().heartbeat_at = at;
        })
    };
    let left = || {
        x.m.db.read(|d| {
            [
                d.volumes.contains_key(&v),
                d.dicts.contains_key(&dict),
                d.queues.contains_key(&queue),
            ]
        })
    };
    last_seen(310.0);
    x.m.reap().await;
    assert_eq!(left(), [true; 3], "deleted between two heartbeats");
    last_seen(3600.0);
    x.m.reap().await;
    assert_eq!(left(), [false; 3], "kept after its client left");
    assert!(x.mock.volume.lock().await.is_empty());
}

/// A Function container still writes to its volumes: they are not deleted
/// under it.
#[tokio::test]
async fn a_volume_a_function_container_mounts_is_not_deleted() {
    let x = fixture();
    let c = caller("modal_test");
    let id = volume(&x, &c, "data", "main").await.unwrap();
    x.app(&c, "ap-1");
    x.function(&c, "fu-1", "ap-1");
    x.m.db.write(|d| {
        let def = pb::Function {
            volume_mounts: vec![pb::VolumeMount {
                volume_id: id.clone(),
                mount_path: "/data".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        d.functions.get_mut("fu-1").unwrap().definition = enc(&def);
    });
    x.container("fu-1", "ta-1");
    let gone = || pb::VolumeDeleteRequest {
        volume_id: id.clone(),
        ..Default::default()
    };
    let e = x.api().h_volume_delete(req(&c, gone())).await.unwrap_err();
    assert_eq!(e.code(), tonic::Code::FailedPrecondition);
    x.m.fns.lock().unwrap().queues.clear();
    x.api().h_volume_delete(req(&c, gone())).await.unwrap();
}

/// A renamed environment keeps what is in it and takes no other's place.
#[tokio::test]
async fn an_environment_is_renamed_with_what_is_in_it() {
    let x = fixture();
    let c = caller("modal_test");
    for name in ["dev", "prod"] {
        let q = pb::EnvironmentCreateRequest {
            name: name.into(),
            ..Default::default()
        };
        x.api().h_environment_create(req(&c, q)).await.unwrap();
    }
    let id = volume(&x, &c, "data", "dev").await.unwrap();
    let rename = |to: &str| pb::EnvironmentUpdateRequest {
        current_name: "dev".into(),
        name: Some(to.into()),
        ..Default::default()
    };
    for taken in ["prod", "main"] {
        let r = x.api().h_environment_update(req(&c, rename(taken))).await;
        assert_eq!(r.unwrap_err().code(), tonic::Code::AlreadyExists, "{taken}");
    }
    let r = x.api().h_environment_update(req(&c, rename("test"))).await;
    assert_eq!(r.unwrap().into_inner().name, "test");
    assert_eq!(volume(&x, &c, "data", "test").await.unwrap(), id);
}

#[tokio::test]
async fn a_volume_is_not_renamed_to_what_is_no_name() {
    let x = fixture();
    let c = caller("modal_test");
    let id = volume(&x, &c, "data", "main").await.unwrap();
    for name in ["", "a/b", "../x"] {
        let r = pb::VolumeRenameRequest {
            volume_id: id.clone(),
            name: name.into(),
        };
        let e = x.api().h_volume_rename(req(&c, r)).await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::InvalidArgument, "{name:?}");
    }
}

/// The last push is tried again when the host is busy: the guest and its files
/// are gone after it.
#[tokio::test]
async fn the_final_push_outlasts_a_busy_host() {
    let x = fixture();
    let s = synced(&x, Default::default()).await;
    let state = x.mock.state("modal-sb-1").await.unwrap();
    state.put_file("/vol/result", b"42".to_vec());
    x.mock.volume_write_failures.store(1, Ordering::SeqCst);
    s.stop().await;
    let vol = x.mock.volume.lock().await;
    let saved = vol.get("modal-volumes/v/result").map(Vec::as_slice);
    assert_eq!(saved, Some(&b"42"[..]));
}

/// A file no volume takes is not read into the gateway again and again, and
/// does not keep the others from being saved.
#[tokio::test]
async fn a_file_too_large_for_the_volume_is_left_alone() {
    let x = fixture();
    let s = synced(&x, Default::default()).await;
    let state = x.mock.state("modal-sb-1").await.unwrap();
    state.put_file("/vol/huge", vec![0; (8 << 20) + 1]);
    state.put_file("/vol/most", vec![1; 8 << 20]);
    assert_eq!(s.push().await, 0, "nothing another try would save");
    let vol = x.mock.volume.lock().await;
    assert!(!vol.contains_key("modal-volumes/v/huge"));
    assert_eq!(vol["modal-volumes/v/most"].len(), 8 << 20);
}

/// The archive a mount is filled from, sent a file at a time, is a whole one.
#[tokio::test]
async fn a_mount_is_filled_with_every_file_of_the_volume() {
    let x = fixture();
    let c = caller("modal_test");
    x.sandbox(&c, "sb-1", SbState::Running, 60).await;
    let state = x.mock.state("modal-sb-1").await.unwrap();
    let archive = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = archive.clone();
    *state.script_handler.lock().unwrap() = Some(Arc::new(move |s, _| {
        let start = s.started_processes().pop()?.config?;
        if start.args.join(" ").contains("tar -xf") {
            let is_tar = |(p, _): &(String, Vec<u8>)| start.args.contains(p);
            *seen.lock().unwrap() = s.files().into_iter().find(is_tar)?.1;
        }
        Some((0, vec![], vec![]))
    }));
    let who = Identity::default();
    let files = [
        ("a".to_string(), vec![7; 3 << 20]),
        ("empty".to_string(), vec![]),
        (format!("{}/b", "long".repeat(40)), b"b".to_vec()),
    ];
    for (p, d) in &files {
        let key = format!("modal-volumes/v/{p}");
        x.mock.volume_write(&who, &key, d.clone()).await.unwrap();
    }
    let client = x.mock.spacesd(&who, "modal-sb-1").await.unwrap();
    let s = VolSync::new(who, x.mock.clone(), client, "root".into());
    s.add("/vol", "modal-volumes/v", false).await.unwrap();
    let archive = archive.lock().unwrap().clone();
    let mut got = std::collections::BTreeMap::new();
    for e in tar::Archive::new(archive.as_slice()).entries().unwrap() {
        let mut e = e.unwrap();
        let path = e.path().unwrap().to_str().unwrap().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut e, &mut data).unwrap();
        got.insert(path, data);
    }
    assert_eq!(got, files.into());
}

/// A change the guest makes during `reload` is still committed.
#[tokio::test]
async fn a_change_during_reload_is_not_lost() {
    let x = fixture();
    let s = synced(&x, Default::default()).await;
    let who = Identity::default();
    x.mock
        .volume_write(&who, "modal-volumes/v/new", b"n".to_vec())
        .await
        .unwrap();
    s.reload().await.unwrap();
    s.push().await;
    let vol = x.mock.volume.lock().await;
    assert_eq!(vol["modal-volumes/v/a"], b"changed meanwhile");
}

// ---- queues --------------------------------------------------------------------

/// Waiting on an empty queue does not rewrite the gateway's state.
#[tokio::test]
async fn an_idle_queue_poll_saves_nothing() {
    let x = fixture();
    let c = caller("modal_test");
    let q = pb::QueueGetOrCreateRequest {
        deployment_name: "q".into(),
        object_creation_type: pb::ObjectCreationType::CreateIfMissing as i32,
        ..Default::default()
    };
    let made = x.api().h_queue_get_or_create(req(&c, q)).await.unwrap();
    let id = made.into_inner().queue_id;
    // Once the creation is saved, see whether another save comes.
    x.m.db.settle();
    let file = x.m.cfg.dir.join("objects.json");
    std::fs::remove_file(&file).unwrap();
    let get = pb::QueueGetRequest {
        queue_id: id,
        timeout: 0.3,
        ..Default::default()
    };
    let got = x.api().h_queue_get(req(&c, get)).await.unwrap();
    assert!(got.into_inner().values.is_empty());
    x.m.db.settle();
    assert!(!file.exists(), "polling saved the state");
}

// ---- images --------------------------------------------------------------------

/// A build goes on, and ends, when the only one waiting for it leaves.
#[tokio::test]
async fn an_abandoned_build_finishes() {
    let x = fixture();
    let c = caller("modal_test");
    let commands = ["FROM ghcr.io/trycua/linux:24.04", "RUN true"];
    x.image(&c, "im-1", Status::Pending, &commands);
    x.mock.create_delay_ms.store(200, Ordering::SeqCst);
    let wait = x.m.ensure_image("im-1".into());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), wait)
            .await
            .is_err()
    );
    eventually("the image is built", async || {
        x.m.image("im-1").unwrap().status == Status::Built
    })
    .await;
    assert!(x.m.live.builds.lock().await.is_empty());
    assert!(x.mock.names().await.is_empty(), "the build Space is gone");
}

/// A build a restart interrupted starts again when it is asked for.
#[tokio::test]
async fn an_interrupted_build_starts_again() {
    let x = fixture();
    let c = caller("modal_test");
    let get = || pb::ImageGetOrCreateRequest {
        image: Some(pb::Image {
            dockerfile_commands: vec!["FROM ghcr.io/trycua/linux:24.04".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let id = x.api().image_get_or_create(req(&c, get())).await.unwrap();
    let id = id.into_inner().image_id;
    let built = async || x.m.image(&id).unwrap().status == Status::Built;
    eventually("the image is built", built).await;
    x.m.db.write(|d| {
        let i = d.images.get_mut(&id).unwrap();
        i.status = Status::Building;
        i.built = None;
    });
    let again = x.api().image_get_or_create(req(&c, get())).await.unwrap();
    assert_eq!(again.into_inner().image_id, id);
    eventually("the image is built again", built).await;
}

// ---- Functions -----------------------------------------------------------------

/// No request of one key takes a secret, a mount, a Function or a call of
/// another.
#[tokio::test]
async fn functions_and_secrets_belong_to_their_key() {
    let x = fixture();
    let (a, b) = (caller("modal_test"), caller("modal_other"));
    for (c, n) in [(&a, "1"), (&b, "2")] {
        x.app(c, &format!("ap-{n}"));
        x.function(c, &format!("fu-{n}"), &format!("ap-{n}"));
        x.secret(c, &format!("st-{n}"));
        let id = format!("mo-{n}");
        let mount = MountRec {
            id: id.clone(),
            key_id: c.key_id(),
            name: None,
            created_at: 0.0,
            files: vec![],
        };
        let class = ClassRec {
            id: format!("cs-{n}"),
            key_id: c.key_id(),
            app_id: format!("ap-{n}"),
            name: "C".into(),
            methods: vec![],
            created_at: 0.0,
        };
        x.m.db.write(|d| {
            d.mounts.insert(id, mount);
            d.classes.insert(class.id.clone(), class);
        });
    }
    let api = x.api();
    let denied = |code: tonic::Code| assert_eq!(code, tonic::Code::NotFound);

    // Parameters bound with another key's secret or mount.
    let bind = |secret: &str, mount: &str| pb::FunctionBindParamsRequest {
        function_id: "fu-2".into(),
        function_options: Some(pb::FunctionOptions {
            secret_ids: vec![secret.into()],
            mount_ids: vec![mount.into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    for (s, m) in [("st-1", "mo-2"), ("st-2", "mo-1")] {
        let r = api.h_function_bind_params(req(&b, bind(s, m))).await;
        denied(r.unwrap_err().code());
    }
    let ok = api.h_function_bind_params(req(&b, bind("st-2", "mo-2")));
    ok.await.unwrap();

    // An image built with them.
    let image = |secret: &str, mount: &str| pb::ImageGetOrCreateRequest {
        image: Some(pb::Image {
            dockerfile_commands: vec!["FROM ghcr.io/trycua/linux:24.04".into()],
            secret_ids: vec![secret.into()],
            context_mount_id: mount.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    for (s, m) in [("st-1", "mo-2"), ("st-2", "mo-1")] {
        let r = api.image_get_or_create(req(&b, image(s, m))).await;
        denied(r.unwrap_err().code());
    }

    // An App that publishes another key's Function or class.
    for (f, c) in [("fu-1", "cs-2"), ("fu-2", "cs-1")] {
        let q = pb::AppPublishRequest {
            app_id: "ap-2".into(),
            function_ids: [("f".to_string(), f.to_string())].into(),
            class_ids: [("C".to_string(), c.to_string())].into(),
            ..Default::default()
        };
        denied(api.h_app_publish(req(&b, q)).await.unwrap_err().code());
    }

    // A container of one key: the inputs, calls and containers of the other.
    let call = x.call(&a, "fu-1");
    x.container("fu-1", "ta-1");
    x.container("fu-2", "ta-2");
    let q = pb::FunctionGetInputsRequest {
        function_id: "fu-1".into(),
        ..Default::default()
    };
    let r = api.h_function_get_inputs(from_task(&b, "ta-2", q)).await;
    denied(r.unwrap_err().code());
    let q = pb::FunctionCallPutDataRequest {
        call_info: Some(pb::function_call_put_data_request::CallInfo::FunctionCallId(call.clone())),
        data_chunks: vec![pb::DataChunk::default()],
    };
    let r = api.h_function_call_put_data_out(from_task(&b, "ta-2", q));
    denied(r.await.unwrap_err().code());
    let input = {
        let g = x.m.fns.lock().unwrap();
        g.calls[&call].inputs[0].input_id.clone()
    };
    for named in [call.clone(), String::new()] {
        let q = pb::FunctionPutOutputsRequest {
            outputs: vec![pb::FunctionPutOutputsItem {
                function_call_id: named,
                input_id: input.clone(),
                result: Some(pb::GenericResult {
                    status: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = api.h_function_put_outputs(from_task(&b, "ta-2", q));
        r.await.unwrap();
    }
    let q = pb::ContainerStopRequest {
        task_id: "ta-1".into(),
        ..Default::default()
    };
    api.h_container_stop(req(&b, q.clone())).await.unwrap();
    {
        let g = x.m.fns.lock().unwrap();
        assert!(
            g.calls[&call].inputs[0].output.is_none(),
            "a foreign result"
        );
        assert!(!g.queues["fu-1"].containers["ta-1"].stop, "a foreign stop");
    }
    api.h_container_stop(req(&a, q)).await.unwrap();
    let g = x.m.fns.lock().unwrap();
    assert!(g.queues["fu-1"].containers["ta-1"].stop);
}

/// A container is busy with the inputs it was given, not with those that
/// were over by then: otherwise it never counts as idle again.
#[tokio::test]
async fn skipped_inputs_do_not_keep_a_container_busy() {
    let x = fixture();
    let c = caller("modal_test");
    x.app(&c, "ap-1");
    x.function(&c, "fu-1", "ap-1");
    x.call(&c, "fu-1");
    x.container("fu-1", "ta-1");
    {
        let mut g = x.m.fns.lock().unwrap();
        let q = g.queues.get_mut("fu-1").unwrap();
        q.pending.push_front(("fc-gone".into(), "in-gone".into()));
    }
    let q = pb::FunctionGetInputsRequest {
        function_id: "fu-1".into(),
        batch_max_size: 2,
        ..Default::default()
    };
    let api = x.api();
    let r = api.h_function_get_inputs(from_task(&c, "ta-1", q));
    assert_eq!(r.await.unwrap().into_inner().inputs.len(), 1);
    let g = x.m.fns.lock().unwrap();
    assert_eq!(g.queues["fu-1"].containers["ta-1"].running_inputs, 1);
}

/// Reading a call's stream from the last possible index is just empty.
#[tokio::test]
async fn a_huge_stream_index_does_not_break_the_calls() {
    let x = fixture();
    let c = caller("modal_test");
    x.app(&c, "ap-1");
    x.function(&c, "fu-1", "ap-1");
    let call = x.call(&c, "fu-1");
    let q = pb::FunctionCallGetDataRequest {
        call_info: Some(pb::function_call_get_data_request::CallInfo::FunctionCallId(call)),
        last_index: u64::MAX,
    };
    let r = x.api().h_function_call_get_data_out(req(&c, q)).await;
    let _stream = r.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(x.m.fns.lock().is_ok(), "the shared state is poisoned");
}

/// Results are kept for a week, not for the life of the gateway; a call
/// still running is kept however old it is.
#[tokio::test]
async fn old_calls_are_forgotten() {
    let x = fixture();
    let c = caller("modal_test");
    x.app(&c, "ap-1");
    x.function(&c, "fu-1", "ap-1");
    let calls: Vec<String> = (0..3).map(|_| x.call(&c, "fu-1")).collect();
    for id in &calls[..2] {
        x.m.cancel_call(&c, id, false).unwrap();
    }
    {
        let mut g = x.m.fns.lock().unwrap();
        for id in [&calls[0], &calls[2]] {
            g.calls.get_mut(id).unwrap().created_at -= 8.0 * 86_400.0;
        }
    }
    x.m.reap().await;
    let g = x.m.fns.lock().unwrap();
    let left: Vec<bool> = calls.iter().map(|id| g.calls.contains_key(id)).collect();
    assert_eq!(left, [false, true, true]);
}

/// Containers that never end by themselves.
#[derive(Default)]
struct Stuck {
    started: AtomicUsize,
    killed: Arc<AtomicUsize>,
}

struct StuckHandle(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl ContainerHandle for StuckHandle {
    async fn wait(&self) -> Option<i32> {
        std::future::pending().await
    }
    async fn kill(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl ContainerRuntime for Stuck {
    async fn start(
        &self,
        _m: &Arc<Modal>,
        _spec: ContainerSpec,
        _logs: LogSink,
    ) -> Result<Box<dyn ContainerHandle>, String> {
        self.started.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(StuckHandle(self.killed.clone())))
    }
}

/// Stopping an App ends its Functions: what waits is told so, no container
/// starts any more, and one that ignores the request is ended.
#[tokio::test]
async fn a_stopped_app_runs_no_functions() {
    let mut x = fixture();
    let rt = Arc::new(Stuck::default());
    Arc::get_mut(&mut x.m).unwrap().containers = rt.clone();
    let c = caller("modal_test");
    x.app(&c, "ap-1");
    x.image(&c, "im-1", Status::Built, &[]);
    x.function(&c, "fu-1", "ap-1");
    let scaler = tokio::spawn(super::containers::autoscaler(Arc::downgrade(&x.m)));
    let call = x.call(&c, "fu-1");
    eventually("a container runs", async || {
        let g = x.m.fns.lock().unwrap();
        g.queues["fu-1"].containers.len() == 1
    })
    .await;
    let stop = pb::AppStopRequest {
        app_id: "ap-1".into(),
        ..Default::default()
    };
    x.api().app_stop(req(&c, stop)).await.unwrap();
    eventually("the input is ended", async || {
        let g = x.m.fns.lock().unwrap();
        let out = g.calls[&call].inputs[0].output.clone();
        out.and_then(|o| o.result).is_some_and(|r| r.status == 3)
    })
    .await;
    eventually("the container is ended", async || {
        rt.killed.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(rt.started.load(Ordering::SeqCst), 1);
    scaler.abort();
}
