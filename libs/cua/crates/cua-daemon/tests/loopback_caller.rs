//! A call on the loopback listener is this machine's user: a caller header
//! the client sets is dropped, so the call is the owner's. Only the 0600
//! socket's peer (the host's cua-spacesd) forwards another caller.
//! Temp dirs and loopback only.

use cua_daemon::server::{ServerConfig, start};
use cua_daemon::{Runtime as DaemonRuntime, RuntimeConfig};
use cua_proto::env::v1 as pb;
#[cfg(unix)]
use cua_proto::env::v1::host_jobs_service_client::HostJobsServiceClient;
use cua_proto::env::v1::host_snapshots_service_client::HostSnapshotsServiceClient;
use std::time::Duration;

#[tokio::test]
async fn a_caller_header_on_the_loopback_listener_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        ..Default::default()
    })
    .unwrap();
    let handle = start(
        runtime,
        ServerConfig {
            socket_path: None,
            loopback: Some(([127, 0, 0, 1], 0).into()),
            token: "t0k3n".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    let channel = tonic::transport::Endpoint::from_shared(handle.loopback_url.clone().unwrap())
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = HostSnapshotsServiceClient::new(channel);

    // Exporting a checkpoint is the owner's alone. With no such checkpoint
    // the owner is told so; a forged editor would be told it is not allowed.
    let export = |caller: Option<&str>| {
        let mut req = tonic::Request::new(pb::ExportHostSnapshotRequest {
            name: "nothing".into(),
            ..Default::default()
        });
        req.metadata_mut()
            .insert("authorization", "Bearer t0k3n".parse().unwrap());
        if let Some(c) = caller {
            req.metadata_mut()
                .insert("x-cua-host-caller", c.parse().unwrap());
        }
        req
    };
    let forged = r#"{"account":"someone-else","role":"shared","via":"relay"}"#;
    let status = client
        .export_host_snapshot(export(Some(forged)))
        .await
        .unwrap_err();
    assert_ne!(
        status.code(),
        tonic::Code::PermissionDenied,
        "the forged caller was honored: {status}"
    );
    // The same call with no header is the owner's, so it fails alike.
    let own = client.export_host_snapshot(export(None)).await.unwrap_err();
    assert_eq!(status.code(), own.code());
}

/// Over the socket each job call is the forwarded caller's: who may not run
/// jobs here gets none of them, and a caller that cannot be read is no owner.
#[cfg(unix)]
#[tokio::test]
async fn every_job_call_on_the_socket_is_checked_as_its_caller() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        ..Default::default()
    })
    .unwrap();
    let socket = dir.path().join("d.sock");
    let _handle = start(
        runtime,
        ServerConfig {
            socket_path: Some(socket.clone()),
            loopback: None,
            token: "t0k3n".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "only this user connects");
    }
    let channel = tonic::transport::Endpoint::from_static("http://daemon")
        .connect_with_connector(tower::service_fn(move |_: http::Uri| {
            let socket = socket.clone();
            async move {
                let s = tokio::net::UnixStream::connect(socket).await?;
                std::io::Result::Ok(hyper_util::rt::TokioIo::new(s))
            }
        }))
        .await
        .unwrap();
    let mut client = HostJobsServiceClient::new(channel);
    fn of<T>(who: &str, message: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(message);
        req.metadata_mut()
            .insert("x-cua-host-caller", who.parse().unwrap());
        req
    }
    for who in [
        r#"{"account":"eve","role":"viewer","via":"relay"}"#,
        r#"{"account":"local","role":"shared","via":"relay"}"#,
        r#"{"account":"local/x","role":"shared","via":"relay"}"#,
        r#"{"account":"","role":"shared","via":"relay"}"#,
        r#"{"account":"eve","role":"admin","via":"relay"}"#,
        "not json",
    ] {
        let id = || "p-1".to_string();
        let run = pb::RunHostJobsRequest::default();
        let get = pb::GetHostJobRequest {
            job_id: id(),
            ..Default::default()
        };
        let cancel = pb::CancelHostJobRequest {
            job_id: id(),
            ..Default::default()
        };
        let list = pb::ListHostJobsRequest::default();
        let refused = [
            client.run_host_jobs(of(who, run)).await.err(),
            client.get_host_job(of(who, get)).await.err(),
            client.list_host_jobs(of(who, list)).await.err(),
            client.cancel_host_job(of(who, cancel)).await.err(),
        ];
        for e in refused {
            let e = e.expect("refused");
            assert!(
                matches!(
                    e.code(),
                    tonic::Code::PermissionDenied | tonic::Code::InvalidArgument
                ),
                "{who}: {e}"
            );
        }
    }
}
