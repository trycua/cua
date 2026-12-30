// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a check cleans up is its own: windows and volumes that belong to the
//! user of the guest survive a doctor run. The guest is a fake on loopback.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_proto::env::v1::volume_service_server::{VolumeService, VolumeServiceServer};
use cua_proto::env::v1::windows_service_server::{WindowsService, WindowsServiceServer};
use cua_spacesd_client::diagnose::Status as CheckStatus;
use cua_spacesd_client::manifest::LaunchApp;
use cua_spacesd_client::{pb, ConnectOptions, SpacesdClient};
use cua_spacesd_doctor::checks;
use tonic::{Request, Response, Status};

type Reply<T> = Result<Response<T>, Status>;

#[derive(Default)]
struct Guest {
    windows: Vec<pb::WindowInfo>,
    /// Appears (and is not in the answer) when an app is launched.
    launches: Option<pb::WindowInfo>,
    closed: Vec<String>,
    /// The attached volume: its id and mount point.
    volume: Option<(String, String)>,
    /// What AttachVolume does.
    attach: Attach,
    detached: Vec<String>,
    /// What else is in the directory of the mount point (which the desktop
    /// user can write to) when AttachVolume is called.
    beside_mount: Vec<std::ffi::OsString>,
}

#[derive(Default, Clone, Copy)]
enum Attach {
    /// Fails, and a client attaches the user's volume at the same time.
    #[default]
    UserIsFaster,
    /// Attaches, but the answer never arrives.
    NoAnswer,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Guest>>);

fn window(id: &str, title: &str) -> pb::WindowInfo {
    pb::WindowInfo {
        r#ref: Some(pb::WindowRef {
            id: id.into(),
            epoch: 1,
        }),
        title: title.into(),
        ..Default::default()
    }
}

fn unused<T>() -> Reply<T> {
    Err(Status::unimplemented("not used by this check"))
}

#[tonic::async_trait]
impl WindowsService for Fake {
    type WatchWindowsStream = futures_util::stream::Empty<Result<pb::WatchWindowsResponse, Status>>;

    async fn list_windows(
        &self,
        request: Request<pb::ListWindowsRequest>,
    ) -> Reply<pb::ListWindowsResponse> {
        let title = request
            .into_inner()
            .filter
            .unwrap_or_default()
            .title_contains;
        let mut windows = self.0.lock().unwrap().windows.clone();
        windows.retain(|w| w.title.contains(&title));
        Ok(Response::new(pb::ListWindowsResponse { windows }))
    }

    async fn launch_app(&self, _: Request<pb::LaunchAppRequest>) -> Reply<pb::LaunchAppResponse> {
        let mut guest = self.0.lock().unwrap();
        let opened = guest.launches.take();
        guest.windows.extend(opened);
        Ok(Response::new(pb::LaunchAppResponse {
            pid: 7,
            windows: Vec::new(),
        }))
    }

    async fn close_window(
        &self,
        request: Request<pb::CloseWindowRequest>,
    ) -> Reply<pb::CloseWindowResponse> {
        let id = request.into_inner().window.unwrap_or_default().id;
        let mut guest = self.0.lock().unwrap();
        guest
            .windows
            .retain(|w| w.r#ref.as_ref().is_none_or(|r| r.id != id));
        guest.closed.push(id);
        Ok(Response::new(pb::CloseWindowResponse::default()))
    }

    async fn watch_windows(
        &self,
        _: Request<pb::WatchWindowsRequest>,
    ) -> Reply<Self::WatchWindowsStream> {
        unused()
    }
    async fn get_window(&self, _: Request<pb::GetWindowRequest>) -> Reply<pb::GetWindowResponse> {
        unused()
    }
    async fn activate_window(
        &self,
        _: Request<pb::ActivateWindowRequest>,
    ) -> Reply<pb::ActivateWindowResponse> {
        unused()
    }
    async fn set_window_bounds(
        &self,
        _: Request<pb::SetWindowBoundsRequest>,
    ) -> Reply<pb::SetWindowBoundsResponse> {
        unused()
    }
    async fn minimize_window(
        &self,
        _: Request<pb::MinimizeWindowRequest>,
    ) -> Reply<pb::MinimizeWindowResponse> {
        unused()
    }
    async fn maximize_window(
        &self,
        _: Request<pb::MaximizeWindowRequest>,
    ) -> Reply<pb::MaximizeWindowResponse> {
        unused()
    }
    async fn restore_window(
        &self,
        _: Request<pb::RestoreWindowRequest>,
    ) -> Reply<pb::RestoreWindowResponse> {
        unused()
    }
    async fn open(&self, _: Request<pb::OpenRequest>) -> Reply<pb::OpenResponse> {
        unused()
    }
}

#[tonic::async_trait]
impl VolumeService for Fake {
    async fn attach_volume(
        &self,
        request: Request<pb::AttachVolumeRequest>,
    ) -> Reply<pb::AttachVolumeResponse> {
        let attach = {
            let mut guest = self.0.lock().unwrap();
            let mount_path = request.into_inner().mount_path;
            let shared = std::path::Path::new(&mount_path).parent().unwrap();
            guest.beside_mount = std::fs::read_dir(shared)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            guest.volume = Some(match guest.attach {
                Attach::UserIsFaster => ("vol-user".into(), "/volume".into()),
                Attach::NoAnswer => ("vol-doctor".into(), mount_path),
            });
            guest.attach
        };
        match attach {
            Attach::UserIsFaster => Err(Status::aborted("another client attached a volume")),
            Attach::NoAnswer => std::future::pending().await,
        }
    }

    async fn detach_volume(
        &self,
        request: Request<pb::DetachVolumeRequest>,
    ) -> Reply<pb::DetachVolumeResponse> {
        let mut guest = self.0.lock().unwrap();
        let id = request.into_inner().volume_id;
        // As the service does: no id means whatever is attached.
        if id.is_empty() || guest.volume.as_ref().is_some_and(|(v, _)| *v == id) {
            guest.volume = None;
        }
        guest.detached.push(id);
        Ok(Response::new(pb::DetachVolumeResponse {}))
    }

    async fn get_volume_status(
        &self,
        _: Request<pb::GetVolumeStatusRequest>,
    ) -> Reply<pb::GetVolumeStatusResponse> {
        let volume = self.0.lock().unwrap().volume.clone();
        Ok(Response::new(match volume {
            None => pb::GetVolumeStatusResponse {
                state: pb::VolumeState::Detached as i32,
                ..Default::default()
            },
            Some((volume_id, mount_path)) => pb::GetVolumeStatusResponse {
                state: pb::VolumeState::WaitingForClient as i32,
                volume_id,
                mount_path,
                ..Default::default()
            },
        }))
    }
}

async fn serve(guest: Guest) -> (SpacesdClient, Arc<Mutex<Guest>>) {
    let fake = Fake(Arc::new(Mutex::new(guest)));
    let state = fake.0.clone();
    let incoming =
        tonic::transport::server::TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(WindowsServiceServer::new(fake.clone()))
            .add_service(VolumeServiceServer::new(fake))
            .serve_with_incoming(incoming),
    );
    let mut options = ConnectOptions::parse(&format!("http://{addr}")).unwrap();
    options.probe = false;
    (SpacesdClient::connect(options).await.unwrap(), state)
}

fn browser() -> LaunchApp {
    LaunchApp {
        app: "browser".into(),
        window_match: "Browser".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn launching_an_app_closes_only_the_window_it_opened() {
    let (client, guest) = serve(Guest {
        windows: vec![window("user", "Draft - Browser")],
        launches: Some(window("doctor", "New Tab - Browser")),
        ..Default::default()
    })
    .await;
    let check = checks::desktop::launch_app(&client, &browser(), None).await;
    assert_eq!(check.status, CheckStatus::Pass, "{}", check.message);
    let guest = guest.lock().unwrap();
    assert_eq!(guest.closed, ["doctor"]);
    assert_eq!(guest.windows.len(), 1);
}

#[tokio::test]
async fn a_volume_attached_meanwhile_stays_attached() {
    let (client, guest) = serve(Guest::default()).await;
    let work = Duration::from_secs(20);
    let check = checks::volume::mount_round_trip(&client, "n1", work).await;
    assert_eq!(check.status, CheckStatus::Fail, "{}", check.message);
    let guest = guest.lock().unwrap();
    assert!(guest.detached.is_empty(), "{:?}", guest.detached);
    assert!(guest.volume.is_some());
}

#[tokio::test]
async fn a_volume_attached_without_an_answer_is_detached() {
    let (client, guest) = serve(Guest {
        attach: Attach::NoAnswer,
        ..Default::default()
    })
    .await;
    let work = Duration::from_secs(5);
    let check = checks::volume::mount_round_trip(&client, "n2", work).await;
    assert_eq!(check.status, CheckStatus::Fail, "{}", check.message);
    let guest = guest.lock().unwrap();
    assert_eq!(guest.detached, ["vol-doctor"]);
    assert!(guest.volume.is_none());
}

/// The doctor may be root, and every user can write where the mount point
/// goes: a link planted there in place of the volume's own files would be
/// followed.
#[tokio::test]
async fn the_volumes_own_files_are_not_beside_the_mount_point() {
    let (client, guest) = serve(Guest::default()).await;
    let work = Duration::from_secs(20);
    checks::volume::mount_round_trip(&client, "n3", work).await;
    let guest = guest.lock().unwrap();
    assert!(guest.volume.is_some(), "AttachVolume was called");
    assert!(guest.beside_mount.is_empty(), "{:?}", guest.beside_mount);
}
