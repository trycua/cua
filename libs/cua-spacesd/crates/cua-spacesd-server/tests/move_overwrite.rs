// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `Move` never loses content. Runs against the in-process server, or any
//! driver with `CUA_ENV_TEST_TARGET` (see `common`).

mod common;

use cua_proto::env::v1::*;
use cua_spacesd_client::{SpacesdClient, TransportPreference};
use tonic::Code;

use common::*;

struct Moves {
    t: Target,
    c: SpacesdClient,
}

impl Moves {
    /// `w/a`, `w/b` (files) and `w/p/child/x`.
    async fn new() -> Self {
        let t = target().await;
        let c = t.client(TransportPreference::Native).await;
        let moves = Self { t, c };
        moves
            .sh("mkdir -p p/child && printf a > a && printf b > b && printf x > p/child/x")
            .await;
        moves
    }

    async fn sh(&self, script: &str) -> String {
        let w = self.t.path("w");
        let (code, out) = run_sh(&self.c, &format!("mkdir -p '{w}' && cd '{w}' && {script}")).await;
        assert_eq!(code, Some(0), "{script}");
        String::from_utf8(out).unwrap()
    }

    /// Every path, then every file's content.
    async fn tree(&self) -> String {
        self.sh("find . | sort; find . -type f | sort | while read -r f; do echo \"$f=$(cat \"$f\")\"; done")
            .await
    }

    async fn overwrite(&self, from: &str, to: &str) -> Result<EntryInfo, tonic::Status> {
        self.c
            .filesystem()
            .r#move(MoveRequest {
                source: self.t.path(&format!("w/{from}")),
                destination: self.t.path(&format!("w/{to}")),
                overwrite: true,
                create_parents: true,
                ..Default::default()
            })
            .await
            .map(|r| r.into_inner().entry.unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_path_onto_itself_keeps_it() {
    let m = Moves::new().await;
    m.sh("ln -s p link").await;
    let before = m.tree().await;
    assert_eq!(m.overwrite("a", "a").await.unwrap().size, 1);
    m.overwrite("p/child/x", "link/child/x").await.unwrap();
    m.overwrite("p", "p").await.unwrap();
    assert_eq!(m.tree().await, before);
    m.t.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_move_changes_nothing() {
    let m = Moves::new().await;
    let before = m.tree().await;
    for (from, to, code) in [
        ("p/child", "p", Code::InvalidArgument),
        ("p", "p/child", Code::InvalidArgument),
        ("p", "p/new/deeper", Code::InvalidArgument),
        ("missing", "a", Code::NotFound),
        ("missing", "p", Code::NotFound),
    ] {
        let error = m.overwrite(from, to).await.unwrap_err();
        assert_eq!(error.code(), code, "{from} to {to}: {error}");
        assert_eq!(m.tree().await, before, "{from} to {to}");
    }
    m.t.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overwrite_replaces_the_destination() {
    let m = Moves::new().await;
    assert_eq!(m.overwrite("a", "b").await.unwrap().name, "b");
    m.overwrite("p/child", "b").await.unwrap();
    m.sh("printf c > c").await;
    m.overwrite("c", "p").await.unwrap();
    assert_eq!(m.tree().await, ".\n./b\n./b/x\n./p\n./b/x=x\n./p=c\n");
    m.sh("mkdir d && printf d > d/y").await;
    m.overwrite("d", "b").await.unwrap();
    assert_eq!(m.tree().await, ".\n./b\n./b/y\n./p\n./b/y=d\n./p=c\n");
    // Only the case changes: also one file where case is ignored.
    m.overwrite("p", "P").await.unwrap();
    assert_eq!(m.sh("ls -A | cat; cat P").await, "P\nb\nc");
    m.t.cleanup().await;
}
