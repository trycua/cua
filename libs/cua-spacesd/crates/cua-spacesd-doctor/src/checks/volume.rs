// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `volume`: the guest mount of Cua Volume, end to end, with the doctor as
//! the client. The doctor serves a throwaway volume (a temporary directory,
//! never the user's), asks the driver to mount it at a temporary path,
//! reads a file it wrote, writes one back through the mount, checks the
//! write landed in its volume, and detaches. A claimed `volume.mount`
//! (image.json `features_required`, with the backend in
//! `feature_attributes`) fails `--strict` when any step fails.

use std::sync::Arc;
use std::time::Duration;

use cua_spacesd_client::diagnose::{Check, Status};
use cua_spacesd_client::{pb, SpacesdClient};
use futures_util::{SinkExt as _, StreamExt as _};
use guest_tungstenite::tungstenite::Message;

use crate::{Ctx, Recorder};

const VOLUME: &str = "feature:volume.mount";

pub async fn run(ctx: &Ctx, rec: &mut Recorder<'_>) {
    if !rec.wants_group("volume") {
        return;
    }
    if ctx.manifest.manifest.not_applicable("volume.mount") {
        rec.skip(
            "volume.mount",
            &[VOLUME],
            "not_applicable",
            "the image lists volume.mount as not applicable (claims.features_not_applicable)"
                .into(),
        )
        .await;
        return;
    }
    if !ctx.supports("volume.mount") {
        let message = format!(
            "volume.mount unsupported: {}",
            ctx.limitation("volume.mount")
        );
        if ctx.manifest.manifest.requires("volume.mount") {
            rec.push(Check::new("volume.mount", Status::Fail, message), &[VOLUME])
                .await;
        } else {
            rec.skip("volume.mount", &[VOLUME], "optional_unavailable", message)
                .await;
        }
        return;
    }
    rec.run_undoing("volume.mount", &[VOLUME], Duration::from_secs(90), |work| {
        mount_round_trip(&ctx.client, &ctx.nonce, work)
    })
    .await;
}

/// Mounts a throwaway volume in the guest and uses it like any program. Works
/// for at most `work`, then detaches it.
pub async fn mount_round_trip(client: &SpacesdClient, nonce: &str, work: Duration) -> Check {
    let id = "volume.mount";
    let deadline = tokio::time::Instant::now() + work;
    let late = || format!("timed out after {} ms", work.as_millis());
    let mut volume = client.volume();
    let status = volume.get_volume_status(pb::GetVolumeStatusRequest {});
    let before = match tokio::time::timeout_at(deadline, status).await {
        Err(_) => return Check::new(id, Status::Fail, late()),
        Ok(Ok(r)) => r.into_inner(),
        Ok(Err(s)) => {
            return Check::new(
                id,
                Status::Fail,
                format!("GetVolumeStatus: {}", s.message()),
            )
        }
    };
    if pb::VolumeState::try_from(before.state).unwrap_or_default() != pb::VolumeState::Detached {
        // AttachVolume replaces the current mount: never do that to a
        // client's live volume.
        return Check::new(
            id,
            Status::Skip,
            format!(
                "a volume is attached at {}; not replacing it",
                before.mount_path
            ),
        );
    }
    let temporary = || {
        tempfile::Builder::new()
            .prefix("cua-doctor-volume-")
            .tempdir()
    };
    // The volume's own files stay where only the doctor can write: it usually
    // runs as root, and would follow what another user plants.
    let (own, shared) = match (temporary(), temporary()) {
        (Ok(own), Ok(shared)) => (own, shared),
        (Err(e), _) | (_, Err(e)) => {
            return Check::new(id, Status::Fail, format!("temporary directory: {e}"))
        }
    };
    // The driver runs as the desktop user and creates the mount point (as
    // itself): the directory for that is sticky and world-writable, like /tmp.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(shared.path(), std::fs::Permissions::from_mode(0o1777));
    }
    let mount = shared.path().join("mnt");
    // Serves the volume until it is detached (stopped on drop): unmounting
    // one whose server is gone can hang.
    let mut peers = tokio::task::JoinSet::new();
    let mut attached = None;
    let trip = round_trip(client, own.path(), &mount, nonce, &mut peers, &mut attached);
    let result = tokio::time::timeout_at(deadline, trip)
        .await
        .unwrap_or_else(|_| Err(late()));
    // Always leave nothing behind.
    let detach = detach_own(client, attached, shared.path());
    let _ = tokio::time::timeout(2 * crate::TIDY_TIME, detach).await;
    drop(peers);
    match result {
        Ok((backend, ms)) => Check::new(
            id,
            Status::Pass,
            format!("mounted over {backend}, read and wrote through it ({ms} ms)"),
        )
        .fact("backend", backend),
        Err(e) => Check::new(id, Status::Fail, e)
            .fix("check the image's FUSE (Linux: fuse3, /dev/fuse, sudo for the driver's user) or NFS client (macOS: /sbin/mount_nfs; Windows: Client for NFS, and 127.0.0.1:111 free for its portmapper)"),
    }
}

/// Detaches the volume this check attached, and no other: a client may have
/// attached the user's meanwhile. `attached` is its id; when AttachVolume was
/// never answered, it is known by its mount point in `dir`.
async fn detach_own(client: &SpacesdClient, attached: Option<String>, dir: &std::path::Path) {
    let mut volume = client.volume();
    let volume_id = match attached {
        Some(id) => id,
        None => {
            let Ok(current) = volume
                .get_volume_status(pb::GetVolumeStatusRequest {})
                .await
            else {
                return;
            };
            let current = current.into_inner();
            if current.volume_id.is_empty()
                || !std::path::Path::new(&current.mount_path).starts_with(dir)
            {
                return;
            }
            current.volume_id
        }
    };
    let _ = volume
        .detach_volume(pb::DetachVolumeRequest { volume_id })
        .await;
}

/// Reads the file with `want` in it through the mount and writes one back. The
/// mount point is the desktop user's, who can put anything there, and the
/// doctor may be root: a report never quotes what it read, and the write only
/// ever makes a new file.
fn use_mount(mount: &std::path::Path, want: &str) -> Result<(), String> {
    use std::io::{Read as _, Write as _};
    let mut got = Vec::new();
    crate::sys::open_regular(&mount.join("public/doctor.txt"))
        .and_then(|file| file.take(want.len() as u64 + 1).read_to_end(&mut got))
        .map_err(|e| format!("read through the mount: {e}"))?;
    if got != want.as_bytes() {
        return Err("read something else through the mount than the doctor's file".into());
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(mount.join("public/from-guest.txt"))
        .and_then(|mut file| file.write_all(b"written in the guest"))
        .map_err(|e| format!("write through the mount: {e}"))
}

/// Serves a volume kept in `dir` and has it mounted at `mount`. `attached_id`
/// gets the id of the volume as soon as there is one.
async fn round_trip(
    client: &SpacesdClient,
    dir: &std::path::Path,
    mount: &std::path::Path,
    nonce: &str,
    peers: &mut tokio::task::JoinSet<()>,
    attached_id: &mut Option<String>,
) -> Result<(String, u128), String> {
    use cua_volume::{Condition, Context, Drive};
    let t0 = std::time::Instant::now();
    let drive = Drive::open_local(&dir.join("home"));
    let probe = format!("doctor volume probe {nonce}");
    drive
        .session(Context::user())
        .write(
            "public/doctor.txt",
            probe.clone().into_bytes(),
            Condition::None,
        )
        .await
        .map_err(|e| format!("the doctor's volume: {e}"))?;
    let vfs = cua_volume::vfs::Vfs::new(&drive, Context::user(), None, None, &dir.join("state"))
        .map_err(|e| e.to_string())?;
    let servers = Arc::new(
        cua_volume::guest::GuestServers::start(vfs)
            .await
            .map_err(|e| e.to_string())?,
    );
    let attached = client
        .volume()
        .attach_volume(pb::AttachVolumeRequest {
            mount_path: mount.to_string_lossy().into_owned(),
            ticket_ttl: None,
            binds: Vec::new(),
        })
        .await
        .map_err(|s| format!("AttachVolume: {}", s.message()))?
        .into_inner();
    *attached_id = Some(attached.volume_id.clone()).filter(|id| !id.is_empty());
    let ws_path = if attached.ws_path.is_empty() {
        format!(
            "{}?ticket={}",
            cua_proto::metadata::VOLUME_WS_PATH,
            attached.ticket
        )
    } else {
        attached.ws_path.clone()
    };
    let ws = client
        .open_websocket(&ws_path)
        .await
        .map_err(|e| format!("/volume socket: {e}"))?;
    let (sink, stream) = ws.split();
    let sink = sink.with(|bytes: Vec<u8>| async move {
        Ok::<_, guest_tungstenite::tungstenite::Error>(Message::Binary(bytes.into()))
    });
    let source = stream.filter_map(|m| async move {
        match m {
            Ok(Message::Binary(b)) => Some(b.to_vec()),
            _ => None,
        }
    });
    peers.spawn(cua_hotspot::peer::serve_egress(
        Box::pin(source),
        Box::pin(sink),
        servers.dialer(),
    ));
    let outcome = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = client
                .volume()
                .get_volume_status(pb::GetVolumeStatusRequest {})
                .await
                .map_err(|s| format!("GetVolumeStatus: {}", s.message()))?
                .into_inner();
            match pb::VolumeState::try_from(s.state).unwrap_or_default() {
                pb::VolumeState::Mounted => break,
                pb::VolumeState::Error => return Err(format!("the mount failed: {}", s.detail)),
                _ if tokio::time::Instant::now() > deadline => {
                    return Err("the volume did not mount in 30 s".into());
                }
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        let mount = mount.to_path_buf();
        tokio::task::spawn_blocking(move || use_mount(&mount, &probe))
            .await
            .map_err(|e| e.to_string())??;
        // The write lands in the doctor's volume (on close, or 1.5 s idle
        // over NFS).
        for _ in 0..50 {
            if let Ok((b, _)) = drive
                .session(Context::user())
                .read("public/from-guest.txt", None)
                .await
            {
                if b == b"written in the guest" {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err("the guest's write never reached the volume".into())
    }
    .await;
    let _ = client
        .volume()
        .detach_volume(pb::DetachVolumeRequest {
            volume_id: attached.volume_id.clone(),
        })
        .await;
    peers.abort_all();
    outcome?;
    // Detaching must leave no mount behind.
    for _ in 0..50 {
        if !cua_spacesd_server::services::volume::is_mounted_async(mount).await {
            return Ok((attached.backend, t0.elapsed().as_millis()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "{} is still mounted after detaching",
        mount.display()
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::use_mount;
    use std::os::unix::fs::symlink;

    /// The desktop user swapped the mount for a directory of links to files
    /// only the doctor (root) can reach.
    #[test]
    fn a_planted_mount_neither_leaks_nor_overwrites_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "root's secret").unwrap();
        let public = dir.path().join("mnt/public");
        std::fs::create_dir_all(&public).unwrap();
        symlink(&victim, public.join("from-guest.txt")).unwrap();

        symlink(&victim, public.join("doctor.txt")).unwrap();
        let error = use_mount(&dir.path().join("mnt"), "probe").unwrap_err();
        assert!(!error.contains("secret"), "{error}");

        std::fs::remove_file(public.join("doctor.txt")).unwrap();
        std::fs::write(public.join("doctor.txt"), "probe").unwrap();
        assert!(use_mount(&dir.path().join("mnt"), "probe").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "root's secret");
    }

    #[test]
    fn a_volume_is_read_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public");
        std::fs::create_dir(&public).unwrap();
        std::fs::write(public.join("doctor.txt"), "probe").unwrap();
        use_mount(dir.path(), "probe").unwrap();
        let written = std::fs::read(public.join("from-guest.txt")).unwrap();
        assert_eq!(written, b"written in the guest");
    }
}
