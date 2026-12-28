// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The check catalogue. Each module is one group (the id's first segment).
//!
//! | group | what |
//! |---|---|
//! | `meta` | reachability, versions and pins, health, `--print-config`, the manifest itself |
//! | `capabilities` | the claims diff: required features supported, limitations named, unclaimed features |
//! | `driver` | linked cua-driver: tool registry, contract tools, schema hash pin, `health_report` |
//! | `mcp` | `/mcp` initialize and `tools/list` agree with `DriverService` |
//! | `build` | running build identities (git sha, executable sha256) and injected overlays still in effect |
//! | `process` | run, exit codes, stdin, PTY, signals |
//! | `files` | chunked upload/download round trip, ops, watch, signed URL, chunk limit |
//! | `network` | DNS, tunnel forward round trip |
//! | `tunnel` | forward list/close/revoke, foreign hosts refused, forged and cross-scope tickets refused |
//! | `hotspot` | status; reverse-SOCKS egress with the doctor as the peer (loopback echo only) |
//! | `volume` | the Cua Volume guest mount end to end, with the doctor serving a throwaway volume |
//! | `teleport` | receive side: manifest, import verification, fixture import into a throwaway home, file transfer |
//! | `auth` | token delivery mode and its file contract, token not leaked, unauthenticated refused |
//! | `time` | clock skew, NTP sync (VMs), time zone |
//! | `resources` | disk, inodes, `/dev/shm`, memory, CPUs |
//! | `init` | units of the image's init system running, none failed, restart policy |
//! | `services` | the image's claimed network services answer (RFB banner, HTTP readiness, SSH banner) |
//! | `software` | claimed apps and tools answer at the claimed versions; simulator runtimes are exactly the claimed set |
//! | `viewer` | the HTML5 viewer page is served; viewer tickets are scoped |
//! | `compat` | pre-rename links, unit alias and environment spellings |
//! | `annotations` | manifest labels agree with the live guest |
//! | `fixtures`, `screenshot`, `windows`, `input`, `a11y` | desktop checks on doctor-owned fixture windows |
//! | `stream` | every compiled encoder (encode, decode, PSNR), a live media session, QUIC |
//! | `audio` | backend and devices, tone capture, uplink loopback, A/V sync |
//! | `presence` | join, own heartbeat, leave |

pub mod annotations;
pub mod audio;
pub mod auth;
pub mod build;
pub mod capabilities;
pub mod compat;
pub mod desktop;
pub mod driver;
pub mod fidelity;
pub mod files;
pub mod init;
pub mod mcp;
pub mod meta;
pub mod network;
pub mod presence;
pub mod process;
pub mod resources;
pub mod services;
pub mod software;
pub mod stream;
pub mod teleport;
pub mod time;
pub mod tunnel;
pub mod viewer;
pub mod volume;

use crate::{Ctx, Recorder};

/// Runs every group in dependency order. A group that does not come back is
/// abandoned a while after the run's deadline and reported.
pub async fn run_all(ctx: &Ctx, rec: &mut Recorder<'_>) {
    macro_rules! groups {
        ($($group:ident),* $(,)?) => {$(
            let limit = ctx.remaining() + crate::GROUP_GRACE;
            // On the heap: the groups' futures are large, and a poll goes
            // through all that hold them on one worker's stack.
            let group = Box::pin($group::run(ctx, rec));
            if tokio::time::timeout(limit, group).await.is_err() {
                group_hung(rec, stringify!($group)).await;
            }
        )*};
    }
    groups!(
        meta,
        capabilities,
        driver,
        mcp,
        build,
        process,
        files,
        teleport,
        network,
        tunnel,
        volume,
        auth,
        time,
        resources,
        init,
        services,
        software,
        viewer,
        compat,
        annotations,
        stream,
        desktop,
        audio,
        presence,
    );
}

async fn group_hung(rec: &mut Recorder<'_>, group: &str) {
    use cua_spacesd_client::diagnose::{Check, Status};
    rec.push(
        Check::new(
            format!("{group}.finished"),
            Status::Fail,
            "the group was still running long after the run's deadline",
        )
        .fix("a service hangs; see the spacesd log"),
        &["core"],
    )
    .await;
}

/// Short helper: `pass` / `fail` with a message.
pub(crate) fn verdict(ok: bool) -> cua_spacesd_client::diagnose::Status {
    if ok {
        cua_spacesd_client::diagnose::Status::Pass
    } else {
        cua_spacesd_client::diagnose::Status::Fail
    }
}
