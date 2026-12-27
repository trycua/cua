//! A containerDisk is used only when its disk is self-contained: a pull
//! refuses an image that refers to other files, and a cached disk is checked
//! again on every use. Against a loopback plain-HTTP registry; its own test
//! binary, since it sets env vars.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_image::containerdisk::{pack, pull};
use cua_image::digest::sha256_bytes;
use cua_image::media_types::OCI_MANIFEST;
use cua_image::{ImageCache, ImageError, RegistryClient};
use cua_vmm::VmmError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Docs = HashMap<String, (String, Vec<u8>)>;

async fn serve(listener: TcpListener, docs: Arc<Docs>) {
    // Bounded: the test aborts this task; one request per connection.
    for _ in 0..200 {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        let docs = docs.clone();
        tokio::spawn(async move {
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0u8; 4096];
                match s.read(&mut buf).await {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            let req = String::from_utf8_lossy(&req).to_string();
            let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
            let ok = ("application/json".to_string(), b"{}".to_vec());
            let (status, (mime, body)) = match docs.get(&path) {
                Some(d) => ("200 OK", d.clone()),
                None if path == "/v2/" => ("200 OK", ok),
                None => ("404 Not Found", ok),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nDocker-Content-Digest: {}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                sha256_bytes(&body),
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            if !req.starts_with("HEAD ") {
                let _ = s.write_all(&body).await;
            }
        });
    }
}

fn publish(docs: &mut Docs, dir: &Path, repo: &str, disk: &[u8]) {
    let file = dir.join(format!("{repo}.disk"));
    std::fs::write(&file, disk).unwrap();
    let img = pack(&file, "arm64", &dir.join(repo)).unwrap();
    let blob = "application/octet-stream".to_string();
    docs.insert(
        format!("/v2/{repo}/blobs/{}", img.config_descriptor().digest),
        (blob.clone(), img.config.clone()),
    );
    for (d, path) in &img.layers {
        docs.insert(
            format!("/v2/{repo}/blobs/{}", d.digest),
            (blob.clone(), std::fs::read(path).unwrap()),
        );
    }
    let m = serde_json::to_vec(&img.manifest()).unwrap();
    for tag in ["1".to_string(), sha256_bytes(&m)] {
        docs.insert(
            format!("/v2/{repo}/manifests/{tag}"),
            (OCI_MANIFEST.to_string(), m.clone()),
        );
    }
}

/// A minimal qcow2 header, with a backing file when asked.
fn qcow2(backing: Option<&str>) -> Vec<u8> {
    let mut b = vec![0u8; 1 << 16];
    b[..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
    b[20..24].copy_from_slice(&16u32.to_be_bytes());
    b[24..32].copy_from_slice(&(1u64 << 30).to_be_bytes());
    b[100..104].copy_from_slice(&104u32.to_be_bytes());
    if let Some(name) = backing {
        b[8..16].copy_from_slice(&512u64.to_be_bytes());
        b[16..20].copy_from_slice(&(name.len() as u32).to_be_bytes());
        b[512..512 + name.len()].copy_from_slice(name.as_bytes());
    }
    b
}

fn disks(cache: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(cache.join("disks"))
        .into_iter()
        .flatten()
        .flat_map(|e| std::fs::read_dir(e.unwrap().path()).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("disk.")
        })
        .collect()
}

#[tokio::test]
async fn only_admitted_disks_leave_the_cache() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let good = qcow2(None);
    let evil = qcow2(Some("../../../../../../etc/passwd"));
    let mut docs = Docs::new();
    publish(&mut docs, dir, "good", &good);
    publish(&mut docs, dir, "raw", &[7u8; 4096]);
    publish(&mut docs, dir, "evil", &evil);
    publish(
        &mut docs,
        dir,
        "vmdk",
        b"# Disk DescriptorFile\nversion=1\n",
    );
    // The same registry, having lost its layers (the gzip blobs).
    let mut lost = docs.clone();
    lost.retain(|_, (_, body)| !body.starts_with(b"\x1f\x8b"));
    let server = tokio::spawn(serve(listener, Arc::new(docs)));
    // SAFETY: this test binary runs this one test; nothing else reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("DOCKER_CONFIG", dir.join("none"));
        std::env::set_var("CUA_REGISTRY_CRED_HELPERS", "0");
        std::env::set_var("CUA_HOME", dir.join("home"));
        std::env::set_var("CUA_DISK_MIN_FREE", "0");
    }
    let client = RegistryClient::new(vec![host.clone()]);
    let get = async |cache: &ImageCache, repo: &str| {
        pull(&client, cache, &format!("{host}/{repo}:1"), "arm64").await
    };

    // An unsafe image is refused, by name, and leaves no disk behind.
    let refusing = ImageCache::new(dir.join("refusing"));
    for repo in ["evil", "vmdk"] {
        let e = get(&refusing, repo).await.unwrap_err();
        assert!(
            matches!(&e, ImageError::Vmm(VmmError::Refused(m)) if m.contains(repo)),
            "{e:?}"
        );
        assert_eq!(disks(refusing.root()), Vec::<PathBuf>::new());
    }

    let cache = ImageCache::new(dir.join("cache"));
    get(&cache, "raw").await.unwrap();
    let disk = get(&cache, "good").await.unwrap();
    assert_eq!(std::fs::read(&disk).unwrap(), good);
    let record = disk.with_file_name("admission.json");
    let admitted = std::fs::read(&record).unwrap();

    // A cache hit is the same file, not another pull.
    let mtime = || std::fs::metadata(&disk).unwrap().modified().unwrap();
    let before = mtime();
    get(&cache, "good").await.unwrap();
    assert_eq!(mtime(), before);

    // So is a disk cached before admissions were recorded.
    std::fs::remove_file(&record).unwrap();
    get(&cache, "good").await.unwrap();
    assert_eq!(mtime(), before);
    assert_eq!(std::fs::read(&record).unwrap(), admitted);

    // An unsafe disk in the cache is never returned: with no record, with
    // the good disk's, or with one written for it.
    let size = evil.len();
    for forged in [
        None,
        Some(admitted.clone()),
        Some(b"not json".to_vec()),
        Some(
            format!(r#"{{"version":1,"format":"qcow2","size":{size},"mtime_ns":0}}"#).into_bytes(),
        ),
    ] {
        std::fs::write(&disk, &evil).unwrap();
        match &forged {
            None => std::fs::remove_file(&record).unwrap(),
            Some(r) => std::fs::write(&record, r).unwrap(),
        }
        assert_eq!(get(&cache, "good").await.unwrap(), disk);
        assert_eq!(std::fs::read(&disk).unwrap(), good, "{forged:?}");
    }

    // A harmless disk that is not the one recorded is replaced as well.
    std::fs::write(&disk, [1u8; 512]).unwrap();
    get(&cache, "good").await.unwrap();
    assert_eq!(std::fs::read(&disk).unwrap(), good);

    // With the registry gone, an unsafe cached disk is still not returned.
    server.abort();
    std::fs::write(&disk, &evil).unwrap();
    assert!(get(&cache, "good").await.is_err());

    // Removed for a pull that then fails, it leaves no record behind either.
    assert!(disk.exists() && record.exists());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    let server = tokio::spawn(serve(listener, Arc::new(lost)));
    let client = RegistryClient::new(vec![host.clone()]);
    let got = pull(&client, &cache, &format!("{host}/good:1"), "arm64").await;
    assert!(got.is_err(), "{got:?}");
    assert!(!disk.exists() && !record.exists());
    server.abort();
}
