//! A handle whose host is not the Space's own never dials the presence
//! datagram channel (#5672).
//!
//! A `cua daemon` passthrough is on loopback while the Space it reaches is
//! elsewhere: the channel would be dialled at the passthrough's host with
//! the Space's UDP port and never answer. Such a handle is built
//! `without_presence_datagrams`: the join does not ask for the channel and
//! cursors stay on the stream. (This binary registers the process's one
//! datagram channel: a fake that records whether it was asked.)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cua_spaces::presence::{
    DatagramChannel, Identity, PresenceDatagrams, PresenceEvent, register_presence_datagrams,
};
use cua_spaces::{Space, SpaceId};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_spacesd_client::{ConnectOptions, SpacesdClient, pb};

const TOKEN: &str = "presence-passthrough-token-0123456789abcdef";
const T: Duration = Duration::from_secs(5);

/// A channel that only records that it was asked; it never opens.
#[derive(Default)]
struct Recorder {
    asked: AtomicBool,
}

impl PresenceDatagrams for Recorder {
    fn connect<'a>(
        &'a self,
        _space: &'a Space,
        _info: &'a pb::PresenceDatagrams,
        _timeout: Duration,
    ) -> cua_spaces::extension::BoxFuture<'a, cua_spaces::Result<DatagramChannel>> {
        Box::pin(async move {
            self.asked.store(true, Ordering::SeqCst);
            Err(cua_spaces::Error::Stream("no route".into()))
        })
    }
}

fn who(id: &str) -> Identity {
    Identity {
        id: id.into(),
        display_name: id.into(),
        color: String::new(),
        agent: false,
    }
}

/// A remote direct Space attached over `srv`, as the SDK does with a daemon
/// passthrough.
async fn attached(srv: &MockServer) -> Space {
    let mut o = ConnectOptions::parse(&format!("http://{}", srv.addr)).unwrap();
    o.token = Some(TOKEN.into());
    let env = SpacesdClient::connect(o).await.unwrap();
    let caps = env.capabilities().await.unwrap();
    Space::attach(
        SpaceId::parse("direct:100.64.0.7:8443").unwrap(),
        "remote",
        env,
        caps,
        vec![],
    )
}

#[tokio::test]
async fn a_passthrough_handle_keeps_cursors_on_the_stream() {
    let recorder = Arc::new(Recorder::default());
    register_presence_datagrams(recorder.clone());

    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    srv.state.advertise(&["presence"]);
    srv.state.offer_presence_datagrams(pb::PresenceDatagrams {
        endpoint: Some(pb::QuicEndpoint {
            port: 1,
            certificate_sha256: "00".repeat(32),
            alpn: String::new(),
        }),
        ticket: "t".into(),
        ..Default::default()
    });

    // Without the mark, the same handle asks for the channel: the fake is
    // what this test watches.
    let plain = attached(&srv).await;
    let _joined = plain.join_presence(who("plain"), T).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !recorder.asked.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        recorder.asked.load(Ordering::SeqCst),
        "an unmarked direct handle asks for the channel"
    );
    recorder.asked.store(false, Ordering::SeqCst);

    let space = attached(&srv).await.without_presence_datagrams();
    let presence = space.join_presence(who("viewer"), T).await.unwrap();
    let mut observer = attached(&srv)
        .await
        .without_presence_datagrams()
        .join_presence(who("observer"), T)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !recorder.asked.load(Ordering::SeqCst),
        "the passthrough handle dialled the datagram channel"
    );
    assert!(!presence.uses_datagrams());

    // Cursors still travel, on the stream and UpdateCursor.
    let me = presence.me().participant_id.clone();
    presence
        .update_cursor(&cua_spaces::presence::Cursor::at(0.25, 0.75))
        .await
        .unwrap();
    let moved = observer
        .wait_for(T, 50, |e| {
            matches!(e, PresenceEvent::CursorMoved { participant_id, .. } if *participant_id == me)
        })
        .await
        .unwrap();
    assert!(matches!(moved, PresenceEvent::CursorMoved { .. }));
}
