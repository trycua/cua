//! `PullHostSnapshot` from an account this computer is shared with: it says
//! where the files come from and what the checkpoint is, so it must not have
//! this computer read its own folders, use its cloud credentials, call its own
//! services, or open its network to a fork. Hermetic: the engine only records
//! what it is given.

use async_trait::async_trait;
use cua_proto::env::v1 as pb;
use cua_sandbox_core::{
    InstanceStatus, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary, RuntimeError,
    RuntimeResult, Sandboxes,
};
use cua_snapshot_sync::fallback::FallbackStore;
use cua_snapshot_sync::store::Store;
use cua_snapshot_sync::{FileSpec, HTTP_BASE, Manifest};
use cua_spaces::Spaces;
use cua_spaces::host_spaces::{HostCaller, HostSpacesServer, to_status};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tonic::Code;

const ABI: &str = "qemu/test/any";

/// An engine that takes any copied checkpoint.
struct Engine {
    root: PathBuf,
    imported: Mutex<Vec<String>>,
}

fn unused<T>() -> RuntimeResult<T> {
    Err(RuntimeError::Other("unused".into()))
}

#[async_trait]
impl LocalRuntime for Engine {
    fn backend(&self) -> String {
        "qemu".into()
    }
    async fn start(&self, _: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        unused()
    }
    async fn stop(&self, _: &str) -> RuntimeResult<()> {
        unused()
    }
    async fn suspend(&self, _: &str) -> RuntimeResult<()> {
        unused()
    }
    async fn resume(&self, _: &str) -> RuntimeResult<LocalInstance> {
        unused()
    }
    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        Err(RuntimeError::NotFound(name.into()))
    }
    async fn delete(&self, _: &str) -> RuntimeResult<()> {
        unused()
    }
    async fn endpoints(&self, _: &str) -> RuntimeResult<cua_sandbox_core::LocalEndpoints> {
        unused()
    }
    async fn snapshot_abis(&self) -> Vec<String> {
        vec![ABI.into()]
    }
    async fn import_dir_on(&self, _: &str, digest: &str) -> Option<PathBuf> {
        Some(self.root.join(digest))
    }
    async fn import_checkpoint_on(
        &self,
        _: &str,
        checkpoint: &str,
        _: Value,
        _: Vec<(PathBuf, PathBuf)>,
    ) -> RuntimeResult<()> {
        self.imported.lock().unwrap().push(checkpoint.into());
        Ok(())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    engine: Arc<Engine>,
    server: Arc<HostSpacesServer>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine {
        root: dir.path().join("imported"),
        imported: Mutex::default(),
    });
    std::fs::create_dir(&engine.root).unwrap();
    let spaces = Spaces::builder()
        .home(dir.path().join(".cua"))
        .sandboxes(
            Sandboxes::builder()
                .local(engine.clone())
                .state_dir(dir.path().join("state"))
                .build(),
        )
        .build();
    Fixture {
        server: HostSpacesServer::new(spaces),
        engine,
        dir,
    }
}

impl Fixture {
    /// The refusal's code, or `Ok` once the checkpoint is one here.
    async fn pull(&self, who: &str, req: pb::PullHostSnapshotRequest) -> Result<(), tonic::Status> {
        let pulled = self.server.snapshot_pull(&caller(who), req, None).await;
        pulled.map(|_| ()).map_err(|e| to_status(&e))
    }

    fn imported(&self) -> Vec<String> {
        self.engine.imported.lock().unwrap().clone()
    }
}

fn caller(role: &str) -> HostCaller {
    let who = json!({"account": format!("the-{role}"), "role": role, "via": "relay"});
    HostCaller::from_metadata(Some(&who.to_string())).unwrap()
}

/// The record of a checkpoint `name` whose forks get `network`.
fn record(name: &str, network: Value) -> Value {
    json!({
        "name": name, "source": "src", "runtime_type": "qemu",
        "created_at": "2026-01-01T00:00:00+00:00",
        "template": {
            "name": "src", "runtime_type": "qemu", "image": {}, "host": "", "api_port": 0,
            "status": "", "created_at": "", "network_settings": network,
        },
    })
}

fn internet() -> Value {
    json!({"preset": "internet", "custom_base": "internet"})
}

/// A checkpoint exported on another machine, with one file.
async fn exported(dir: &std::path::Path, name: &str) -> (Store, Manifest) {
    let file = dir.join(format!("{name}.img"));
    std::fs::write(&file, name).unwrap();
    let store = Store::at(dir.join("other-machine"));
    let file = FileSpec {
        id: "f0".into(),
        path: file,
        dir: None,
        qcow2_backing: None,
    };
    let rec = record(name, internet());
    let m = store.export(name, "qemu", ABI, json!({}), rec, vec![], vec![file]);
    let m = m.await.unwrap().0;
    (store, m)
}

/// A folder here, or a bucket asked with this computer's credentials at any
/// address: only the owner can have them read.
#[tokio::test]
async fn only_the_owner_has_this_computer_read_a_folder_or_a_bucket() {
    let f = fixture();
    let (store, m) = exported(f.dir.path(), "world").await;
    let folder = f.dir.path().join("owners").display().to_string();
    let shared = FallbackStore::dir(&folder);
    shared.publish(&store, &m, None).await.unwrap();
    let dir = pb::SnapshotFallback {
        dir: folder,
        ..Default::default()
    };
    let bucket = pb::SnapshotFallback {
        s3: Some(pb::SnapshotS3 {
            bucket: "latest".into(),
            endpoint: "http://127.0.0.1:9".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let from = |manifest: Vec<u8>, fallback: &pb::SnapshotFallback| pb::PullHostSnapshotRequest {
        manifest,
        fallback: Some(fallback.clone()),
        name: "world".into(),
        ..Default::default()
    };
    for fallback in [&dir, &bucket] {
        for manifest in [vec![], m.to_bytes()] {
            let e = f.pull("shared", from(manifest, fallback)).await;
            let e = e.expect_err("an editor had it read");
            assert_eq!(e.code(), Code::PermissionDenied, "{e}");
        }
    }
    assert!(f.imported().is_empty());
    f.pull("owner", from(vec![], &dir)).await.unwrap();
    assert_eq!(f.imported(), ["world"]);
}

/// A service on this computer that counts who calls it.
async fn service() -> (String, Arc<AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap().to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    tokio::spawn(async move {
        while l.accept().await.is_ok() {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (at, calls)
}

/// This computer's own services answer its owner's programs, not an editor.
#[tokio::test]
async fn an_editor_cannot_have_this_computer_call_its_own_services() {
    let f = fixture();
    let (_, m) = exported(f.dir.path(), "world").await;
    let (at, calls) = service().await;
    let from = |url: String| pb::PullHostSnapshotRequest {
        manifest: m.to_bytes(),
        sources: vec![pb::SnapshotSource {
            url,
            grant: "g".into(),
            name: "peer".into(),
        }],
        ..Default::default()
    };
    for url in [
        format!("http://{at}{HTTP_BASE}"),
        format!("http://{at}/admin?x="),
        format!("https://{at}{HTTP_BASE}"),
        format!("{}{HTTP_BASE}", at.replace("127.0.0.1", "http://localhost")),
    ] {
        f.pull("shared", from(url.clone())).await.unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{url} was called");
    }
    // The owner's may be here (a tunnel to the other machine).
    let own = from(format!("http://{at}{HTTP_BASE}"));
    f.pull("owner", own).await.unwrap_err();
    assert!(calls.load(Ordering::SeqCst) > 0);
}

/// Forks start with the network a checkpoint says, so an editor's says no
/// more than a Space it creates may have.
#[tokio::test]
async fn an_editors_checkpoint_opens_no_more_than_the_internet() {
    let f = fixture();
    let manifest = |name: &str, network: Value, vmm: Value| Manifest {
        version: cua_snapshot_sync::MANIFEST_VERSION,
        name: name.into(),
        runtime_type: "qemu".into(),
        abi: ABI.into(),
        files: vec![],
        dirs: vec![],
        vmm,
        record: record(name, network),
    };
    let from = |m: &Manifest| pb::PullHostSnapshotRequest {
        manifest: m.to_bytes(),
        ..Default::default()
    };
    let localhost =
        json!({"preset": "localhost", "custom_base": "internet", "localhost_ports": [5432]});
    let proxy = json!({
        "preset": "internet", "custom_base": "internet", "via": "socks5://10.0.0.1:1080",
    });
    let lists = json!({"allow": ["192.168.0.0/16"]});
    let wide = [
        manifest("a", localhost.clone(), json!({})),
        manifest("b", proxy.clone(), json!({})),
        // The engine's own settings win over the record's.
        manifest("c", internet(), json!({"network": localhost})),
        manifest("d", internet(), json!({"network": proxy})),
        manifest("e", internet(), json!({"egress": lists})),
    ];
    for m in &wide {
        let e = f.pull("shared", from(m)).await;
        let e = e.expect_err(&format!("{} was copied", m.name));
        assert_eq!(e.code(), Code::PermissionDenied, "{}: {e}", m.name);
    }
    assert!(f.imported().is_empty());
    let plain = manifest("f", internet(), json!({"network": internet()}));
    f.pull("shared", from(&plain)).await.unwrap();
    f.pull("owner", from(&wide[0])).await.unwrap();
    assert_eq!(f.imported(), ["f", "a"]);
}
