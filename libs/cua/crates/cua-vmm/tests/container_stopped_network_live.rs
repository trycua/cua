// SPDX-License-Identifier: MIT
//! Opt-in: a stopped Space keeps its tree network when another Space is made,
//! and still starts afterwards (#9621). Making a second tree's network frees the
//! address pools of "trees nobody is on"; a stopped container has no endpoint on
//! its network, so it must be counted by attachment, not by endpoint.
//!
//! Also covers a Space already hurt by that: its network removed while it was
//! stopped must start again, not fail with "network not found".
//!
//! Needs a Docker engine; use a throwaway `CUA_HOME`:
//!
//! ```text
//! CUA_HOME=$(mktemp -d) CUA_TEST_ENGINE=unix:///path/docker.sock \
//!   cargo test -p cua-vmm --test container_stopped_network_live -- --ignored --nocapture
//! ```
#![cfg(feature = "container")]

use std::process::Command;

use cua_vmm::container::{ContainerConfig, ContainerRuntime};
use cua_vmm::network::{Mode, hold_mode};
use cua_vmm::{ImageSource, Runtime, StartSpec};

fn docker(engine: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new("docker")
        .args(["--host", engine])
        .args(args)
        .output()
        .expect("docker CLI");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    )
}

/// The names of the tree networks of this home.
fn tree_networks(engine: &str) -> Vec<String> {
    let (_, out) = docker(
        engine,
        &[
            "network",
            "ls",
            "--filter",
            "name=cua-t-",
            "--format",
            "{{.Name}}",
        ],
    );
    out.lines().map(str::to_string).collect()
}

fn running(engine: &str, name: &str) -> bool {
    docker(engine, &["inspect", "-f", "{{.State.Running}}", name]).1 == "true"
}

fn spec(name: &str, image: &str) -> StartSpec {
    let mut s = StartSpec::new(
        name,
        ImageSource::Oci {
            reference: image.into(),
        },
    )
    .command(["sleep", "300"]);
    s.container_runtime = Some("runc".into());
    s
}

/// Stage one, run in its own process by the test below: make Space A and stop it. The daemon that later frees "networks
/// nobody is on" skips a network its own process made in the last five minutes, so A must come from another process,
/// as a Space stopped days ago does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by a_stopped_space_keeps_its_network_and_starts_again"]
async fn stage_make_and_stop_space_a() {
    let engine = std::env::var("CUA_TEST_ENGINE").expect("CUA_TEST_ENGINE=<docker uri>");
    let image = std::env::var("CUA_TEST_IMAGE").unwrap_or_else(|_| "alpine:3.20".into());
    let _secure = hold_mode(Mode::Secure);
    let rt = ContainerRuntime::connect(ContainerConfig {
        endpoint: Some(engine),
        ..Default::default()
    })
    .await
    .unwrap();
    rt.start(&spec("net9621-a", &image)).await.unwrap();
    rt.stop("net9621-a").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker engine"]
async fn a_stopped_space_keeps_its_network_and_starts_again() {
    let home = std::env::var("CUA_HOME").expect("set CUA_HOME to a temporary directory");
    assert!(!home.ends_with("/.cua"), "never the real cua home");
    let engine = std::env::var("CUA_TEST_ENGINE").expect("CUA_TEST_ENGINE=<docker uri>");
    let image = std::env::var("CUA_TEST_IMAGE").unwrap_or_else(|_| "alpine:3.20".into());
    let _secure = hold_mode(Mode::Secure);
    let rt = ContainerRuntime::connect(ContainerConfig {
        endpoint: Some(engine.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let (a, b) = ("net9621-a", "net9621-b");
    for n in [a, b] {
        let _ = rt.delete(n).await;
    }

    let stage = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "stage_make_and_stop_space_a"])
        .output()
        .expect("run stage one");
    assert!(
        stage.status.success(),
        "stage one: {}",
        String::from_utf8_lossy(&stage.stdout)
    );
    let before = tree_networks(&engine);
    assert!(!before.is_empty(), "Space A made no tree network");

    // A second tree's network frees "networks nobody is on" first.
    rt.start(&spec(b, &image)).await.unwrap();
    let after = tree_networks(&engine);
    assert!(
        before.iter().all(|n| after.contains(n)),
        "the stopped Space's network was removed: before {before:?}, after {after:?}"
    );
    rt.start(&spec(a, &image))
        .await
        .expect("the stopped Space starts again");
    assert!(running(&engine, a), "the Space is not running");

    // A Space hurt by an older daemon: its network is gone while it is stopped.
    rt.stop(a).await.unwrap();
    for n in tree_networks(&engine) {
        // Only networks with no live container can go; B is running and keeps its own.
        let _ = docker(&engine, &["network", "rm", &n]);
    }
    rt.start(&spec(a, &image))
        .await
        .expect("a Space whose network was removed starts again");
    assert!(running(&engine, a), "the Space is not running");

    // Deleting a Space still gives its network back: the pool is not leaked.
    for n in [a, b] {
        rt.delete(n).await.unwrap();
    }
    assert!(
        tree_networks(&engine).is_empty(),
        "a deleted Space left its network: {:?}",
        tree_networks(&engine)
    );
}
