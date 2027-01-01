//! A cached layer that is not what was downloaded any more (a power cut or a
//! full disk left it short, or zeros) is downloaded again, not trusted for
//! ever. Against a loopback plain-HTTP registry; its own test binary, since
//! it sets env vars and the process-wide free-space probe.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use cua_image::digest::sha256_bytes;
use cua_image::media_types::{OCI_CONFIG, OCI_LAYER_GZIP, OCI_MANIFEST};
use cua_image::{ImageCache, RegistryClient, containerdisk, rootfs};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Docs = HashMap<String, Vec<u8>>;

async fn serve(listener: TcpListener, docs: Arc<Docs>) {
    // Bounded: the test aborts this task; one request per connection.
    for _ in 0..200 {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0u8; 16 << 10];
        let mut n = 0;
        while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut buf[n..]).await {
                Ok(k) if k > 0 => n += k,
                _ => break,
            }
        }
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = req.split_whitespace().nth(1).unwrap_or("");
        let (status, body) = match docs.get(path) {
            Some(body) => ("200 OK", body.clone()),
            None if path == "/v2/" => ("200 OK", b"{}".to_vec()),
            None => ("404 Not Found", b"{}".to_vec()),
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {OCI_MANIFEST}\r\nDocker-Content-Digest: {}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            sha256_bytes(&body),
            body.len()
        );
        let _ = s.write_all(head.as_bytes()).await;
        if !req.starts_with("HEAD ") {
            let _ = s.write_all(&body).await;
        }
    }
}

/// Puts a one-layer image at `team/<name>:1`.
fn publish(docs: &mut Docs, name: &str, config: &[u8], layer: &[u8]) {
    let (c, l) = (sha256_bytes(config), sha256_bytes(layer));
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2, "mediaType": OCI_MANIFEST,
        "config": {"mediaType": OCI_CONFIG, "digest": c, "size": config.len()},
        "layers": [{"mediaType": OCI_LAYER_GZIP, "digest": l, "size": layer.len()}],
    }))
    .unwrap();
    let digest = sha256_bytes(&manifest);
    let repo = format!("/v2/team/{name}");
    docs.insert(format!("{repo}/blobs/{c}"), config.to_vec());
    docs.insert(format!("{repo}/blobs/{l}"), layer.to_vec());
    docs.insert(format!("{repo}/manifests/{digest}"), manifest.clone());
    docs.insert(format!("{repo}/manifests/1"), manifest);
}

fn rootfs_layer() -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let body = b"hello from the image";
    let mut h = tar::Header::new_gnu();
    h.set_size(body.len() as u64);
    h.set_mode(0o644);
    tar.append_data(&mut h, "etc/hello", &body[..]).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

struct Roomy;

impl cua_vmm::disk::SpaceProbe for Roomy {
    fn space(&self, _: &Path) -> std::io::Result<cua_vmm::disk::Space> {
        Ok(cua_vmm::disk::Space {
            available: 1 << 50,
            total: 1 << 50,
        })
    }
}

#[tokio::test]
async fn a_damaged_cached_layer_is_downloaded_again() {
    let dir = tempfile::tempdir().unwrap();
    let layer = rootfs_layer();
    let config = br#"{"os":"linux","architecture":"amd64","config":{}}"#;
    let mut docs = Docs::new();
    publish(&mut docs, "app", config, &layer);

    let raw = dir.path().join("in.raw");
    let mut f = std::fs::File::create(&raw).unwrap();
    f.write_all(b"the bytes of a raw disk").unwrap();
    drop(f);
    let packed = containerdisk::pack(&raw, "amd64", &dir.path().join("packed")).unwrap();
    let disk_layer = std::fs::read(&packed.layers[0].1).unwrap();
    publish(&mut docs, "disk", &packed.config, &disk_layer);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    let server = tokio::spawn(serve(listener, Arc::new(docs)));
    // SAFETY: this test binary runs this one test; nothing else reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("DOCKER_CONFIG", dir.path());
        std::env::set_var("CUA_HOME", dir.path().join("home"));
        std::env::set_var("CUA_REGISTRY_CRED_HELPERS", "0");
        std::env::set_var("CUA_INSECURE_REGISTRIES", &host);
        std::env::remove_var("CUA_REGISTRY_MIRRORS");
        std::env::remove_var("CUA_REGISTRY_USERNAME");
    }
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let client = RegistryClient::new(vec![host.clone()]);
    let (app, disk) = (format!("{host}/team/app:1"), format!("{host}/team/disk:1"));

    let short = |whole: &[u8]| whole[..whole.len() / 2].to_vec();
    let zeros = |whole: &[u8]| vec![0u8; whole.len()];
    let mut failed = Vec::new();
    // A cache of its own for each, where `layer` is `left`.
    let cache = |name: &str, layer: &[u8], left: Vec<u8>| {
        let cache = ImageCache::new(dir.path().join(name));
        let blob = cache.blob_path(&sha256_bytes(layer)).unwrap();
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, left).unwrap();
        (cache, blob)
    };

    for (name, left) in [("short", short(&layer)), ("zeros", zeros(&layer))] {
        let (cache, blob) = cache(&format!("rootfs-{name}"), &layer, left);
        match rootfs::pull(&client, &cache, &app, "amd64").await {
            Ok(root) => {
                let hello = std::fs::read(root.join("etc/hello")).unwrap_or_default();
                if hello != b"hello from the image" || std::fs::read(&blob).unwrap() != layer {
                    failed.push(format!("rootfs, {name}: not the image"));
                }
            }
            Err(e) => failed.push(format!("rootfs, {name}: {e}")),
        }
    }

    // The microVM's layers, which are not unpacked here.
    let (layers, _) = cache("layers", &layer, short(&layer));
    let got = rootfs::pull_layers(&client, &layers, &app, "amd64")
        .await
        .unwrap();
    if std::fs::read(&got.layers[0]).unwrap() != layer {
        failed.push("layers, short: handed out as it was".into());
    }

    for (name, left) in [("short", short(&disk_layer)), ("zeros", zeros(&disk_layer))] {
        let (cache, _) = cache(&format!("disk-{name}"), &disk_layer, left);
        match containerdisk::pull(&client, &cache, &disk, "amd64").await {
            Ok(p) => assert_eq!(std::fs::read(p).unwrap(), b"the bytes of a raw disk"),
            Err(e) => failed.push(format!("containerdisk, {name}: {e}")),
        }
    }

    // The archive another runtime loads, which checks each digest.
    let (archived, blob) = cache("archive", &layer, zeros(&layer));
    let out = dir.path().join("image.tar");
    match rootfs::pull_oci_archive(&client, &archived, &app, "amd64", &out).await {
        Ok(_) if std::fs::read(&blob).unwrap() == layer => {}
        Ok(_) => failed.push("archive, zeros: packed as it was".into()),
        Err(e) => failed.push(format!("archive, zeros: {e}")),
    }

    // A layer taken from the cache is in use: the cleanup goes by its age.
    let (used, blob) = cache("used", &layer, layer.clone());
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    cua_vmm::disk::mark_used_at(&blob, old);
    rootfs::pull_layers(&client, &used, &app, "amd64")
        .await
        .unwrap();
    let at = cua_vmm::disk::last_used(&blob).unwrap();
    if at.elapsed().unwrap_or_default() > std::time::Duration::from_secs(3600) {
        failed.push("layers, used: not marked".into());
    }

    cua_vmm::disk::set_probe(None);
    server.abort();
    assert!(failed.is_empty(), "{failed:#?}");
}
