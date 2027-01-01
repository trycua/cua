//! Opt-in: a container Space keeps its files across `stop` and `start`
//! (`stop_space` promises "its disk is kept").
//!
//! Needs a Docker engine with gVisor registered the way cua's built-in
//! runtime registers it: `runsc` with `--allow-suid --overlay2=none
//! --host-uds=create`, and `cua-runsc` (the memory-checkpoint wrapper) with
//! `--allow-suid`. Use a throwaway `CUA_HOME`:
//!
//! ```text
//! CUA_HOME=$(mktemp -d) CUA_TEST_ENGINE=unix:///var/run/docker.sock \
//!   cargo test -p cua-vmm --features container --test container_files_live -- --ignored --nocapture
//! ```
#![cfg(feature = "container")]

use std::process::Command;
use std::time::Instant;

use cua_vmm::container::{ContainerConfig, ContainerRuntime};
use cua_vmm::{ImageSource, Runtime, StartSpec};

fn docker(engine: &str, args: &[&str]) -> String {
    let o = Command::new("docker")
        .env("DOCKER_HOST", engine)
        .args(args)
        .output()
        .expect("docker");
    let mut s = String::from_utf8_lossy(&o.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    s.trim().to_string()
}

fn spec(name: &str, image: &str) -> StartSpec {
    let mut s = StartSpec::new(
        name,
        ImageSource::Oci {
            reference: image.into(),
        },
    )
    .command(["sleep", "600"]);
    s.container_runtime = Some("gvisor".into());
    s
}

/// Writes a file in the Space, stops and starts it, and reads the file back
/// (`None` when it is gone).
async fn across_a_restart(
    rt: &ContainerRuntime,
    engine: &str,
    name: &str,
    image: &str,
) -> Option<String> {
    let _ = rt.delete(name).await;
    rt.start(&spec(name, image)).await.unwrap();
    let w = docker(
        engine,
        &[
            "exec",
            name,
            "sh",
            "-c",
            "echo kept > /root/f; echo kept > /opt/f",
        ],
    );
    assert!(w.is_empty(), "write failed: {w}");
    rt.stop(name).await.unwrap();
    rt.start(&spec(name, image)).await.unwrap();
    let f = docker(
        engine,
        &["exec", name, "sh", "-c", "cat /root/f /opt/f 2>&1"],
    );
    (f == "kept\nkept").then_some(f)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker engine with runsc and cua-runsc (boots gVisor)"]
async fn a_stopped_container_space_keeps_its_files_unless_asked_to_discard_them() {
    let home = std::env::var("CUA_HOME").expect("set CUA_HOME to a temporary directory");
    assert!(!home.ends_with("/.cua"), "never the real cua home");
    let engine = std::env::var("CUA_TEST_ENGINE").expect("CUA_TEST_ENGINE=<docker uri>");
    let image = std::env::var("CUA_TEST_IMAGE").unwrap_or_else(|_| "alpine:3.20".into());

    // The default: files are kept, on plain runsc.
    let rt = ContainerRuntime::connect(ContainerConfig {
        endpoint: Some(engine.clone()),
        keep_files: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let kept = across_a_restart(&rt, &engine, "cfl-keep", &image).await;
    let runtime = docker(
        &engine,
        &["inspect", "-f", "{{.HostConfig.Runtime}}", "cfl-keep"],
    );
    let _ = rt.delete("cfl-keep").await;
    assert_eq!(
        runtime, "runsc",
        "a Space that keeps its files runs on plain runsc"
    );
    assert!(kept.is_some(), "the files did not survive stop and start");

    // Asked per Space, with the engine default still `keep`: `discard` runs
    // this one under the wrapper and the files go; the others keep theirs.
    let mut one = spec("cfl-per-start", &image);
    one.keep_files = Some(false);
    let _ = rt.delete("cfl-per-start").await;
    let sup = rt.support().await.clone();
    if sup.ok() {
        rt.start(&one).await.unwrap();
        let runtime = docker(
            &engine,
            &["inspect", "-f", "{{.HostConfig.Runtime}}", "cfl-per-start"],
        );
        let _ = rt.delete("cfl-per-start").await;
        assert_eq!(
            runtime, "cua-runsc",
            "files: discard on one start uses the wrapper"
        );
    }

    // Asking to discard for the whole runtime runs it under the wrapper, as before: the files go.
    let sup = rt.support().await.clone();
    if !sup.ok() {
        eprintln!(
            "skipped the discard half: no cua-runsc here ({:?})",
            sup.memory
        );
        return;
    }
    let rt = ContainerRuntime::connect(ContainerConfig {
        endpoint: Some(engine.clone()),
        keep_files: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let kept = across_a_restart(&rt, &engine, "cfl-discard", &image).await;
    let runtime = docker(
        &engine,
        &["inspect", "-f", "{{.HostConfig.Runtime}}", "cfl-discard"],
    );
    let _ = rt.delete("cfl-discard").await;
    assert_eq!(runtime, "cua-runsc", "keep_files off keeps the wrapper");
    assert!(
        kept.is_none(),
        "the wrapper's overlay survived a stop: {kept:?}"
    );
}

/// A Space that keeps its files has no memory checkpoint, but a checkpoint
/// and a fork still carry its files (the filesystem path).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker engine with runsc and cua-runsc (boots gVisor)"]
async fn a_space_that_keeps_its_files_still_checkpoints_and_forks_with_them() {
    let home = std::env::var("CUA_HOME").expect("set CUA_HOME to a temporary directory");
    assert!(!home.ends_with("/.cua"), "never the real cua home");
    let engine = std::env::var("CUA_TEST_ENGINE").expect("CUA_TEST_ENGINE=<docker uri>");
    let image = std::env::var("CUA_TEST_IMAGE").unwrap_or_else(|_| "alpine:3.20".into());
    let rt = ContainerRuntime::connect(ContainerConfig {
        endpoint: Some(engine.clone()),
        keep_files: true,
        ..Default::default()
    })
    .await
    .unwrap();
    for n in ["cfl-src", "cfl-fork"] {
        let _ = rt.delete(n).await;
    }
    let _ = rt.delete_checkpoint("cfl-ck").await;
    rt.start(&spec("cfl-src", &image)).await.unwrap();
    let w = docker(
        &engine,
        &["exec", "cfl-src", "sh", "-c", "echo from-source > /root/f"],
    );
    assert!(w.is_empty(), "write failed: {w}");

    let t = Instant::now();
    rt.checkpoint("cfl-src", "cfl-ck").await.unwrap();
    eprintln!("checkpoint (files): {} ms", t.elapsed().as_millis());
    let t = Instant::now();
    rt.fork("cfl-ck", "cfl-fork").await.unwrap();
    rt.start(&spec("cfl-fork", &image).clone_existing())
        .await
        .unwrap();
    eprintln!("fork (files): {} ms", t.elapsed().as_millis());
    let f = docker(&engine, &["exec", "cfl-fork", "cat", "/root/f"]);

    for n in ["cfl-src", "cfl-fork"] {
        let _ = rt.delete(n).await;
    }
    let _ = rt.delete_checkpoint("cfl-ck").await;
    assert_eq!(f, "from-source", "the fork has the source's file");
}

trait ExistingImage {
    fn clone_existing(self) -> StartSpec;
}

impl ExistingImage for StartSpec {
    /// The same Space, started from the image `fork` created for it.
    fn clone_existing(mut self) -> StartSpec {
        self.image = ImageSource::Existing;
        self
    }
}
