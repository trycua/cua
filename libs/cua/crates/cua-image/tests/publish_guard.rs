//! A pin is never written twice: `publish` and `promote` look at the tag they
//! are about to write, and only the registry's own "no such tag" makes it free.
//! Against a loopback plain-HTTP registry. Its own test binary, since it sets
//! env vars.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use cua_image::RegistryClient;
use cua_image::digest::sha256_bytes;
use cua_image::media_types::OCI_MANIFEST;
use cua_image::publish::{Pinned, PublishRecord, PublishSpec, promote, publish};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Path to status and body. What is not in it is not found.
type Docs = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;

async fn serve(listener: TcpListener, docs: Docs) {
    for _ in 0..200 {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        let docs = docs.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 << 10];
            let mut n = 0;
            while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf[n..]).await {
                    Ok(k) if k > 0 => n += k,
                    _ => return,
                }
            }
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = req.split_whitespace().nth(1).unwrap_or("");
            let path = path.split('?').next().unwrap_or("");
            let (status, body) = match path {
                "/v2/" => (200, b"{}".to_vec()),
                p => docs.lock().unwrap().get(p).cloned().unwrap_or((
                    404,
                    br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"unknown"}]}"#.to_vec(),
                )),
            };
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {OCI_MANIFEST}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
        });
    }
}

#[tokio::test]
async fn only_a_tag_the_registry_does_not_have_is_free() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    let docs = Docs::default();
    let server = tokio::spawn(serve(listener, docs.clone()));
    let empty = tempfile::tempdir().unwrap();
    // SAFETY: this test binary runs this one test.
    unsafe {
        std::env::set_var("DOCKER_CONFIG", empty.path());
        std::env::set_var("CUA_REGISTRY_CRED_HELPERS", "0");
        std::env::set_var("CUA_INSECURE_REGISTRIES", &host);
    }
    let client = RegistryClient::new(vec![host.clone()]);
    let repo = format!("{host}/team/linux");
    let set = |path: &str, status: u16, body: &[u8]| {
        docs.lock()
            .unwrap()
            .insert(format!("/v2/team/linux/{path}"), (status, body.to_vec()));
    };
    let child = br#"{"schemaVersion":2,"layers":[]}"#;
    set("manifests/child", 200, child);
    let spec = PublishSpec {
        repo: repo.clone(),
        series: "24.04".into(),
        stamp: "20261228-abc1234".into(),
        containerdisks: vec![("amd64".into(), format!("{repo}:child"))],
        rootfs: vec![],
        os: "linux".into(),
        spacesd: true,
        annotations: BTreeMap::new(),
        descriptor_annotations: BTreeMap::new(),
    };
    // A repository with no tags yet.
    publish(&client, &spec, true).await.unwrap();

    let pin = "manifests/24.04-20261228-abc1234";
    // The pin exists, and the tag list says nothing of it: the registry was
    // busy, or it is on a later page.
    set(pin, 200, child);
    let busy = br#"{"errors":[{"code":"TOOMANYREQUESTS","message":"slow down"}]}"#;
    for (status, list) in [
        (429, &busy[..]),
        (500, b"oops"),
        (200, br#"{"name":"team/linux","tags":["child"]}"#),
    ] {
        set("tags/list", status, list);
        let e = publish(&client, &spec, true).await.unwrap_err().to_string();
        assert!(e.contains("24.04-20261228-abc1234"), "{e}");
    }
    // Whether the pin exists cannot be told.
    for status in [429, 500, 401] {
        set(pin, status, busy);
        publish(&client, &spec, true).await.unwrap_err();
    }

    // The same when a moving tag is about to be moved.
    set(pin, 200, child);
    set("manifests/24.04-disk-20261228-abc1234", 200, child);
    set("manifests/24.04-disk", 500, b"oops");
    let pinned = |series: &str| Pinned {
        pin: format!("{series}-20261228-abc1234"),
        moving: series.into(),
        digest: sha256_bytes(child),
    };
    let record = PublishRecord {
        repo,
        series: "24.04".into(),
        stamp: spec.stamp.clone(),
        containerdisk: pinned("24.04-disk"),
        primary: pinned("24.04"),
        primary_is_rootfs: false,
    };
    promote(&client, &record, true).await.unwrap_err();
    server.abort();
}
