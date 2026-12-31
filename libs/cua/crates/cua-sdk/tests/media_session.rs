//! Media sessions against in-process sockets: a sink that is stuck holds up
//! its own session only, and secrets stay out of debug text.

use cua_sdk::{
    FrameSink, HttpHeader, McpConfig, MediaBridge, MediaEvent, MediaSession, PairingCode,
    SpaceStreamTicket, SpacesdHttpHeader, VideoFrame,
};
use futures_util::{SinkExt, StreamExt};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// A sink whose callbacks return only once `open` is set.
#[derive(Default)]
struct Gate {
    open: Arc<AtomicBool>,
    events: AtomicU64,
}

impl Gate {
    fn wait(&self) {
        while !self.open.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl FrameSink for Gate {
    fn on_frame(&self, _: VideoFrame) {
        self.wait();
    }
    fn on_event(&self, _: MediaEvent) {
        self.wait();
        self.events.fetch_add(1, Ordering::SeqCst);
    }
}

/// Opens the gate when the test ends, however it ends.
struct OpenAtEnd(Arc<AtomicBool>);

impl Drop for OpenAtEnd {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A media socket that sends `messages` to each session, then stays open.
async fn serve(messages: Vec<Message>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/media", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let messages = messages.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                for m in messages {
                    if ws.send(m).await.is_err() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            });
        }
    });
    url
}

async fn attach(url: &str, sink: Arc<Gate>) -> Arc<MediaSession> {
    let opening = MediaSession::attach_url(url.into(), vec![], sink, None);
    tokio::time::timeout(Duration::from_secs(5), opening)
        .await
        .expect("the SDK runtime still answers")
        .unwrap()
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect(what);
}

/// The SDK runtime has at most four workers.
#[tokio::test]
async fn stuck_sinks_do_not_hold_up_other_sessions() {
    const EVENTS: u64 = 3000;
    let stats = Message::Text(r#"{"type":"stats"}"#.into());
    let url = serve(vec![stats; EVENTS as usize]).await;
    let open = Arc::new(AtomicBool::new(false));
    let _end = OpenAtEnd(open.clone());
    let mut stuck = Vec::new();
    for _ in 0..5 {
        let sink = Arc::new(Gate {
            open: open.clone(),
            ..Default::default()
        });
        stuck.push((attach(&url, sink.clone()).await, sink));
        // Long enough for its queue to fill.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let healthy = Arc::new(Gate::default());
    healthy.open.store(true, Ordering::SeqCst);
    let session = attach(&url, healthy.clone()).await;
    until("a healthy session gets its events", || {
        healthy.events.load(Ordering::SeqCst) == EVENTS
    })
    .await;
    session.close().await.unwrap();
    // Waiting for a sink loses no event.
    open.store(true, Ordering::SeqCst);
    for (_session, sink) in &stuck {
        until("every event arrives", || {
            sink.events.load(Ordering::SeqCst) == EVENTS
        })
        .await;
    }
}

#[tokio::test]
async fn frames_waiting_for_a_stuck_sink_are_bounded_in_bytes() {
    const FRAMES: u64 = 40;
    const PAYLOAD: usize = 3 << 20;
    let header = br#"{"sequence":1,"codec":"bgra"}"#;
    let mut packet = (header.len() as u32).to_be_bytes().to_vec();
    packet.extend((PAYLOAD as u32).to_be_bytes());
    packet.extend(header);
    packet.resize(packet.len() + PAYLOAD, 0);
    let mut messages = vec![Message::Binary(packet.into()); FRAMES as usize];
    messages.push(Message::Text(r#"{"type":"stats"}"#.into()));
    let url = serve(messages).await;
    let sink = Arc::new(Gate::default());
    let _end = OpenAtEnd(sink.open.clone());
    let session = attach(&url, sink.clone()).await;
    // 64 MiB of 3 MiB frames wait, one is with the sink, the rest drop.
    until("the socket is read to its end", || {
        session.stats().frames_dropped >= FRAMES - 22
    })
    .await;
    sink.open.store(true, Ordering::SeqCst);
    until("the event after the frames arrives", || {
        sink.events.load(Ordering::SeqCst) == 1
    })
    .await;
    let stats = session.stats();
    assert_eq!(stats.frames + stats.frames_dropped, FRAMES);
}

/// The network task waits for a stuck sink and takes no control message. The
/// host is told once the queue is full, everything it took still goes out in
/// order, and so does the close behind it.
#[tokio::test]
async fn control_messages_behind_a_stuck_sink_are_bounded_and_the_close_is_kept() {
    // More than the 1024 that wait for the sink.
    const EVENTS: usize = 1100;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/media", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        for _ in 0..EVENTS {
            ws.send(Message::Text(r#"{"type":"stats"}"#.into()))
                .await
                .unwrap();
        }
        let mut texts = Vec::new();
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => texts.push(text.to_string()),
                Some(Ok(Message::Close(_))) => return texts,
                other => panic!("the socket ended without a close: {other:?}"),
            }
        }
    });
    let sink = Arc::new(Gate::default());
    let _end = OpenAtEnd(sink.open.clone());
    let session = attach(&url, sink.clone()).await;
    let outgoing = session.outgoing();

    let mut taken = Vec::new();
    let refused = loop {
        let text = taken.len().to_string();
        match session.send_control(text.clone()) {
            Ok(()) => taken.push(text),
            Err(e) => break e,
        }
        assert!(taken.len() < 1_000_000, "the queue has no bound");
        // The network task takes some until it is stuck itself.
        if taken.len() % 256 == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    assert!(
        matches!(&refused, cua_sdk::CuaError::Transport(m) if m.contains("1024")),
        "{refused:?}"
    );
    assert!(!outgoing.is_closed());

    drop(session);
    sink.open.store(true, Ordering::SeqCst);
    let got = tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("the close arrives")
        .unwrap();
    assert!(got == taken, "{} of {}", got.len(), taken.len());
    until("the socket is closed", || outgoing.is_closed()).await;
    assert!(!outgoing.send_text("late".into()));
}

#[test]
fn debug_text_carries_no_ticket_code_or_header_value() {
    let url = "ws://127.0.0.1:1/media?ticket=t0psecret".to_string();
    let header = HttpHeader {
        name: "authorization".into(),
        value: "Bearer t0psecret".into(),
    };
    let texts = [
        format!(
            "{:?}",
            SpaceStreamTicket {
                space: "local:a".into(),
                media_session_id: "m1".into(),
                ws_url: url.clone(),
                ticket: "t0psecret".into(),
                ticket_expires_at: None,
                codec: "h264".into(),
                wire_version: 2,
                width: 1,
                height: 1,
                needs_headers: false,
            }
        ),
        format!(
            "{:?}",
            MediaBridge {
                ws_url: url,
                ticket: "t0psecret".into(),
                open_media_response_json: "{}".into(),
            }
        ),
        format!(
            "{:?}",
            McpConfig {
                url: "http://127.0.0.1:1/mcp".into(),
                headers: vec![header],
            }
        ),
        format!(
            "{:?}",
            SpacesdHttpHeader {
                name: "authorization".into(),
                value: "Bearer t0psecret".into(),
            }
        ),
        format!(
            "{:?}",
            PairingCode {
                id: "pc_1".into(),
                code: Some("t0psecret".into()),
                url: Some("https://cua.ai/add/t0psecret".into()),
                install_sh: Some("sh -s -- --pair t0psecret".into()),
                install_powershell: Some("-Pair t0psecret".into()),
                state: "active".into(),
                team: None,
                created_at: 1,
                expires_at: 2,
                used_at: None,
                machine: None,
            }
        ),
    ];
    for text in texts {
        assert!(!text.contains("t0psecret"), "{text}");
    }
}
