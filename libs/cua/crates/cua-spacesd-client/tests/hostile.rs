//! The client against a guest that breaks the contract: answers that never
//! come or never end, offsets and sizes that cannot be, streams that go in
//! circles. Every call ends, with an error, and nothing past what was asked
//! for is kept.
//!
//! The server is a bare `h2` server speaking just enough gRPC, so a test
//! chooses every message.

use bytes::{BufMut, Bytes, BytesMut};
use cua_spacesd_client::{
    ConnectOptions, DownloadOptions, Error, ForwardOptions, ProcessRef, Replay, Result,
    RetryPolicy, SpacesdClient, TransportPreference, UploadOptions,
    error::status_with_reason,
    pb::{self, process_data::Output, process_event::Event, read_file_response::Message as Read},
};
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;

/// How an answer goes on after its messages.
#[derive(Clone)]
enum Then {
    End,
    /// Nothing more, and the call stays open.
    Hang,
    Fail(tonic::Status),
}

#[derive(Clone)]
struct Answer {
    messages: Vec<Bytes>,
    /// Sends the last message this many times more.
    again: usize,
    then: Then,
}

fn message(m: &impl prost::Message) -> Bytes {
    let body = m.encode_to_vec();
    let mut b = BytesMut::with_capacity(5 + body.len());
    b.put_u8(0);
    b.put_u32(body.len() as u32);
    b.extend_from_slice(&body);
    b.freeze()
}

fn answer(m: &impl prost::Message) -> Answer {
    Answer {
        messages: vec![message(m)],
        again: 0,
        then: Then::End,
    }
}

fn hang() -> Answer {
    Answer {
        messages: vec![],
        again: 0,
        then: Then::Hang,
    }
}

fn fail(status: tonic::Status) -> Answer {
    Answer {
        messages: vec![],
        again: 0,
        then: Then::Fail(status),
    }
}

/// `ConnectProcess` and `StartProcess` answers share their wire form.
fn events(events: impl IntoIterator<Item = Event>, then: Then) -> Answer {
    let messages = events
        .into_iter()
        .map(|e| {
            message(&pb::ConnectProcessResponse {
                event: Some(pb::ProcessEvent { event: Some(e) }),
            })
        })
        .collect();
    Answer {
        messages,
        again: 0,
        then,
    }
}

fn started() -> Event {
    Event::Start(pb::ProcessStart {
        pid: 42,
        ..Default::default()
    })
}

fn stdout(offset: u64, data: &[u8]) -> Event {
    Event::Data(pb::ProcessData {
        offset,
        output: Some(Output::Stdout(data.to_vec())),
    })
}

fn read(m: Read) -> Bytes {
    message(&pb::ReadFileResponse { message: Some(m) })
}

fn chunk(offset: u64, data: &[u8]) -> Bytes {
    read(Read::Chunk(pb::FileChunk {
        offset,
        data: data.to_vec(),
    }))
}

type Handler = Arc<dyn Fn(&str, Bytes) -> Answer + Send + Sync>;

async fn serve(
    mut req: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    handler: Handler,
) -> std::result::Result<(), h2::Error> {
    let method = req.uri().path().rsplit('/').next().unwrap().to_owned();
    let mut body = BytesMut::new();
    // An upload stream is answered without being read.
    while method != "WriteFile"
        && let Some(chunk) = req.body_mut().data().await
    {
        let chunk = chunk?;
        req.body_mut()
            .flow_control()
            .release_capacity(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    let body = body.freeze();
    let answer = handler(&method, body.slice(body.len().min(5)..));
    if answer.messages.is_empty() && matches!(answer.then, Then::Hang) {
        std::future::pending::<()>().await;
    }
    let response = http::Response::builder()
        .header("content-type", "application/grpc")
        .body(())
        .unwrap();
    let mut out = respond.send_response(response, false)?;
    let last = answer.messages.last().cloned().into_iter();
    let again = last.flat_map(|m| std::iter::repeat_n(m, answer.again));
    for mut data in answer.messages.iter().cloned().chain(again) {
        while !data.is_empty() {
            out.reserve_capacity(data.len());
            let room = std::future::poll_fn(|cx| out.poll_capacity(cx))
                .await
                .ok_or_else(|| h2::Error::from(h2::Reason::CANCEL))??;
            out.send_data(data.split_to(room.min(data.len())), false)?;
        }
    }
    let status = match answer.then {
        Then::Hang => return std::future::pending().await,
        Then::End => tonic::Status::ok(""),
        Then::Fail(status) => status,
    };
    let mut trailers = http::HeaderMap::new();
    status.add_header(&mut trailers).expect("a status");
    out.send_trailers(trailers)?;
    // Whatever was not read stays unread.
    std::future::pending().await
}

async fn guest(
    handler: impl Fn(&str, Bytes) -> Answer + Send + Sync + 'static,
    options: impl FnOnce(ConnectOptions) -> ConnectOptions,
) -> SpacesdClient {
    let handler: Handler = Arc::new(handler);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut conn = h2::server::handshake(tcp).await.unwrap();
                while let Some(Ok((req, respond))) = conn.accept().await {
                    tokio::spawn(serve(req, respond, handler.clone()));
                }
            });
        }
    });
    let base = ConnectOptions::parse(&format!("http://{addr}"))
        .unwrap()
        .transport(TransportPreference::Native)
        .probe(false)
        .retry(RetryPolicy {
            max_attempts: 4,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(1000),
        });
    SpacesdClient::connect(options(base)).await.unwrap()
}

fn same(o: ConnectOptions) -> ConnectOptions {
    o
}

fn brief(o: ConnectOptions) -> ConnectOptions {
    let t = Duration::from_millis(300);
    o.call_timeout(t).idle_timeout(t).start_timeout(t)
}

/// The error `work` ends with, well before a caller would give up.
async fn error<T: std::fmt::Debug>(work: impl Future<Output = Result<T>>) -> Error {
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .expect("the call never ended")
        .expect_err("a broken answer was accepted")
}

#[track_caller]
fn is_protocol(e: &Error) {
    assert!(matches!(e, Error::Protocol(_)), "{e:?}");
}

#[track_caller]
fn is_timeout(e: &Error) {
    assert!(matches!(e, Error::Timeout(_)), "{e:?}");
}

fn tag() -> ProcessRef {
    ProcessRef::Tag("t".into())
}

// ---- processes ---------------------------------------------------------

#[tokio::test]
async fn output_at_an_impossible_offset_is_refused() {
    let env = guest(
        |_, _| events([started(), stdout(u64::MAX - 1, b"abcd")], Then::Hang),
        same,
    )
    .await;
    let mut handle = env.attach(tag(), Replay::All).await.unwrap();
    is_protocol(&error(handle.next_event()).await);
}

#[tokio::test]
async fn a_process_stream_that_only_starts_runs_out_of_attempts() {
    let keepalive = Event::Keepalive(Default::default());
    let env = guest(
        move |_, _| events([started(), keepalive.clone()], Then::End),
        same,
    )
    .await;
    let mut handle = env.attach(tag(), Replay::All).await.unwrap();
    is_protocol(&error(handle.next_event()).await);
}

#[tokio::test]
async fn attaching_to_a_silent_guest_times_out() {
    let env = guest(|_, _| hang(), brief).await;
    is_timeout(&error(env.attach(tag(), Replay::All)).await);
}

#[tokio::test]
async fn resuming_on_a_guest_gone_silent_times_out() {
    let first = std::sync::atomic::AtomicBool::new(true);
    let env = guest(
        move |_, _| match first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            true => events([started()], Then::End),
            false => hang(),
        },
        brief,
    )
    .await;
    let mut handle = env.attach(tag(), Replay::All).await.unwrap();
    is_timeout(&error(handle.next_event()).await);
}

#[tokio::test]
async fn a_run_past_its_timeout_does_not_wait_for_the_kill() {
    let env = guest(
        |method, _| match method {
            "StartProcess" => events([started()], Then::Hang),
            _ => hang(),
        },
        same,
    )
    .await;
    let command = cua_spacesd_client::Command::new("x").timeout(Duration::from_millis(1));
    is_timeout(&error(env.run(command)).await);
}

#[tokio::test]
async fn output_kept_in_memory_is_bounded_and_its_process_killed() {
    let killed = Arc::new(tokio::sync::Notify::new());
    let kill = killed.clone();
    let env = guest(
        move |method, _| match method {
            "StartProcess" => events(
                std::iter::once(started())
                    .chain((0..64).map(|i| stdout(i << 16, &[b'x'; 1 << 16]))),
                Then::Hang,
            ),
            _ => {
                kill.notify_one();
                answer(&pb::SignalProcessResponse::default())
            }
        },
        |o| o.max_collected_bytes(1 << 20),
    )
    .await;
    let e = error(env.run("yes")).await;
    assert!(matches!(e, Error::LimitExceeded(_)), "{e:?}");
    tokio::time::timeout(Duration::from_secs(5), killed.notified())
        .await
        .expect("the process was left running");
}

// ---- calls -------------------------------------------------------------

#[tokio::test]
async fn calls_a_guest_never_answers_time_out() {
    let env = guest(|_, _| hang(), brief).await;
    is_timeout(&error(env.health()).await);
    is_timeout(&error(env.metrics()).await);
    is_timeout(&error(env.capabilities()).await);
    is_timeout(&error(env.stat("/x")).await);
    is_timeout(&error(env.make_dir("/x")).await);
    is_timeout(&error(env.list_dir("/x", 1)).await);
    is_timeout(&error(env.remove("/x", true)).await);
    is_timeout(&error(env.displays()).await);
    is_timeout(&error(env.get_clipboard()).await);
    is_timeout(&error(env.set_clipboard("x")).await);
    is_timeout(&error(env.screenshot(Default::default())).await);
    is_timeout(&error(env.click(1.0, 1.0)).await);
    is_timeout(&error(env.type_text("x")).await);
    is_timeout(&error(env.open_media(Default::default())).await);
    is_timeout(&error(env.list_processes(true)).await);
    is_timeout(&error(env.agent_run_records()).await);
    is_timeout(&error(env.signal_group(tag(), pb::Signal::Term)).await);
}

#[tokio::test]
async fn waiting_for_the_desktop_ends_when_the_guest_does_not_answer() {
    let env = guest(|_, _| hang(), same).await;
    let e = error(env.wait_desktop_ready(Duration::from_millis(300))).await;
    assert!(matches!(e, Error::DesktopNotReady(_)), "{e:?}");
}

#[tokio::test]
async fn a_guest_cannot_put_a_caller_to_sleep() {
    let env = guest(
        |_, _| {
            fail(status_with_reason(
                tonic::Code::ResourceExhausted,
                pb::ErrorReason::RateLimited,
                "later",
                [("retry_after_ms".to_string(), u64::MAX.to_string())],
            ))
        },
        same,
    )
    .await;
    let e = error(env.health()).await;
    assert!(matches!(e, Error::RateLimited { .. }), "{e:?}");
}

#[tokio::test]
async fn a_guest_does_not_size_the_buffers_here() {
    let env = guest(
        |_, _| {
            answer(&pb::GetCapabilitiesResponse {
                limits: Some(pb::Limits {
                    max_chunk_bytes: u32::MAX,
                    preferred_chunk_bytes: u32::MAX,
                    ..Default::default()
                }),
                ..Default::default()
            })
        },
        same,
    )
    .await;
    assert_eq!(env.chunk_limits().await, (16 << 20, 16 << 20));
}

#[tokio::test]
async fn what_a_guest_says_about_itself_cannot_drive_the_terminal() {
    const EVIL: &str = "no\u{1b}]52;c;cm0=\u{7}";
    fn shows_no_controls(e: &Error) {
        let shown = e.to_string();
        assert!(shown.contains("no\u{fffd}]52"), "{shown:?}");
        assert!(!shown.contains(char::is_control), "{shown:?}");
    }
    let as_user = || DownloadOptions {
        run_as: Some("ada".into()),
        ..Default::default()
    };
    for (limitation, version) in [(Some(EVIL), ""), (None, EVIL)] {
        let env = guest(
            move |method, _| match method {
                "Health" => answer(&pb::HealthResponse {
                    components: vec![pb::ComponentHealth {
                        name: cua_spacesd_client::DESKTOP_COMPONENT.into(),
                        detail: EVIL.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                _ => answer(&pb::GetCapabilitiesResponse {
                    version: version.into(),
                    features: limitation
                        .map(|l| pb::Feature {
                            name: cua_spacesd_client::RUN_AS_FEATURE.into(),
                            limitation: l.into(),
                            ..Default::default()
                        })
                        .into_iter()
                        .collect(),
                    ..Default::default()
                }),
            },
            same,
        )
        .await;
        let mut sink = Vec::new();
        shows_no_controls(&error(env.download_with("/x", as_user(), &mut sink)).await);
        shows_no_controls(&error(env.wait_desktop_ready(Duration::ZERO)).await);
        if limitation.is_none() {
            shows_no_controls(&error(env.forward_tcp(ForwardOptions::new(80))).await);
        }
    }
}

/// The token never leaves in the clear for an address that asks for TLS.
#[tokio::test]
async fn a_tls_scheme_in_capitals_is_still_tls() {
    use tokio::io::AsyncReadExt as _;
    for transport in [TransportPreference::Native, TransportPreference::GrpcWeb] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("GRPCS://{}", listener.local_addr().unwrap());
        let options = ConnectOptions::parse(&url)
            .unwrap()
            .transport(transport)
            .probe(false)
            .token("s3cret");
        let env = SpacesdClient::connect(options).await.unwrap();
        let call = tokio::spawn(async move { env.system().health(pb::HealthRequest {}).await });
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut first = [0u8; 1];
        tcp.read_exact(&mut first).await.unwrap();
        // A TLS handshake record, not `P` of a preface or a `POST`.
        assert_eq!(first, [0x16], "{transport:?}");
        call.abort();
    }
}

#[tokio::test]
async fn a_forward_that_expires_past_the_clock_is_no_panic() {
    let env = guest(
        |method, _| match method {
            "GetCapabilities" => answer(&pb::GetCapabilitiesResponse {
                features: vec![pb::Feature {
                    name: cua_spacesd_client::TUNNEL_FORWARD_FEATURE.into(),
                    supported: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            _ => answer(&pb::ForwardResponse {
                forward_id: "f".into(),
                ws_path: "/tunnel?ticket=t".into(),
                expires_at: Some(pbjson_types::Timestamp {
                    seconds: i64::MAX,
                    nanos: i32::MAX,
                }),
                ..Default::default()
            }),
        },
        same,
    )
    .await;
    let forward = env.forward_tcp(ForwardOptions::new(80)).await.unwrap();
    assert_eq!(forward.forward_id().await, "f");
}

// ---- files -------------------------------------------------------------

#[tokio::test]
async fn a_download_takes_no_more_than_was_asked_for() {
    let env = guest(
        |_, _| Answer {
            messages: vec![chunk(10, b"12345678")],
            again: 0,
            then: Then::Fail(tonic::Status::unavailable("gone")),
        },
        same,
    )
    .await;
    let options = DownloadOptions {
        offset: 10,
        length: 4,
        ..Default::default()
    };
    let mut got = Vec::new();
    is_protocol(&error(env.download_with("/x", options, &mut got)).await);
    assert!(got.is_empty());
}

#[tokio::test]
async fn a_range_past_the_end_of_numbers_is_refused() {
    let env = guest(|_, _| hang(), brief).await;
    let options = DownloadOptions {
        offset: u64::MAX,
        length: 2,
        ..Default::default()
    };
    is_protocol(&error(env.download_with("/x", options, &mut Vec::new())).await);
}

#[tokio::test]
async fn a_download_gone_silent_times_out() {
    let env = guest(
        |_, _| Answer {
            messages: vec![chunk(0, b"1234")],
            again: 0,
            then: Then::Hang,
        },
        brief,
    )
    .await;
    is_timeout(&error(env.download("/x")).await);
}

#[tokio::test]
async fn a_download_kept_in_memory_is_bounded() {
    let env = guest(
        |_, _| Answer {
            messages: (0..64u64)
                .map(|i| chunk(i << 16, &[b'x'; 1 << 16]))
                .collect(),
            again: 0,
            then: Then::Hang,
        },
        |o| brief(o).max_collected_bytes(1 << 20),
    )
    .await;
    let e = error(env.download("/x")).await;
    assert!(matches!(e, Error::LimitExceeded(_)), "{e:?}");
}

/// A guest whose `/x` answers each `ReadFile` with `reads` (given the offset
/// and length asked for) and each `Stat` with `size`. The counter is of the
/// calls made, reads in the low half and stats in the high one.
async fn ranged(
    size: u64,
    reads: impl Fn(u64, u64) -> Answer + Send + Sync + 'static,
    options: impl FnOnce(ConnectOptions) -> ConnectOptions,
) -> (SpacesdClient, Arc<AtomicU64>) {
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let env = guest(
        move |method, body| match method {
            "ReadFile" => {
                seen.fetch_add(1, Ordering::SeqCst);
                let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
                reads(r.offset, r.length)
            }
            "Stat" => {
                seen.fetch_add(1 << 32, Ordering::SeqCst);
                let Read::Entry(entry) = file(size, 1) else {
                    unreachable!()
                };
                answer(&pb::StatResponse { entry: Some(entry) })
            }
            other => panic!("unexpected {other}"),
        },
        options,
    )
    .await;
    (env, calls)
}

/// A whole `ReadFile` answer carrying `data`.
fn sends(offset: u64, data: &[u8]) -> Answer {
    let mut messages = Vec::new();
    if !data.is_empty() {
        messages.push(chunk(offset, data));
    }
    messages.push(read(Read::End(pb::ReadFileEnd::default())));
    Answer {
        messages,
        again: 0,
        then: Then::End,
    }
}

fn internal() -> tonic::Status {
    status_with_reason(
        tonic::Code::Internal,
        pb::ErrorReason::Internal,
        "Input/output error (os error 5)",
        [],
    )
}

#[tokio::test]
async fn a_range_kept_in_memory_is_bounded() {
    for length in [None, Some(0xffff_ffff), Some(u64::MAX)] {
        // From the offset, and from the start of a file that cannot seek.
        for seeks in [true, false] {
            let (env, _) = ranged(
                0,
                move |offset, _| {
                    if offset > 0 && !seeks {
                        return fail(internal());
                    }
                    Answer {
                        messages: (0..64u64)
                            .map(|i| chunk(offset + (i << 16), &[b'x'; 1 << 16]))
                            .collect(),
                        again: 0,
                        then: Then::Hang,
                    }
                },
                |o| brief(o).max_collected_bytes(1 << 20),
            )
            .await;
            let e = error(env.download_range("/x", 7, length, None)).await;
            assert!(matches!(e, Error::LimitExceeded(_)), "{length:?}: {e:?}");
        }
    }
}

/// A file without a size is read from its start, but never past the range.
#[tokio::test]
async fn a_file_that_cannot_seek_is_read_up_to_the_range_only() {
    const FILE: &[u8] = b"0123456789abcdefghij";
    for refuses in [true, false] {
        let (env, calls) = ranged(
            0,
            move |offset, length| match offset {
                0 => {
                    assert_eq!(length, 15);
                    sends(0, &FILE[..15])
                }
                _ if refuses => fail(internal()),
                _ => sends(offset, b""),
            },
            same,
        )
        .await;
        let got = env.download_range("/x", 10, Some(5), None).await.unwrap();
        assert_eq!(got, b"abcde");
        assert_eq!(calls.load(Ordering::SeqCst), (1 << 32) + 2);
    }
}

#[tokio::test]
async fn a_range_keeps_the_error_of_its_read() {
    let invalid = || tonic::Status::invalid_argument("not a regular file");
    // From the start there is nothing else to try; a length of 0 reads there.
    for (offset, length) in [(0, None), (0, Some(4)), (9, Some(0)), (u64::MAX, None)] {
        for status in [internal(), invalid()] {
            let code = status.code();
            let (env, calls) = ranged(0, move |_, _| fail(status.clone()), same).await;
            let e = error(env.download_range("/x", offset, length, None)).await;
            assert_eq!(e.code(), Some(code), "{offset} {length:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{offset} {length:?}");
        }
    }
    // The file is shorter than the offset by the time it is looked at, or
    // empty: the failed read still failed.
    for size in [3, 0] {
        let (env, _) = ranged(
            size,
            move |offset, _| match offset {
                0 => sends(0, &b"abc"[..size as usize]),
                _ => fail(internal()),
            },
            same,
        )
        .await;
        let e = error(env.download_range("/x", 9, None, None)).await;
        assert!(matches!(e, Error::Internal(_)), "{size}: {e:?}");
    }
    // Nothing of the file can be read: not the end of it.
    let (env, _) = ranged(3, move |_, _| fail(invalid()), same).await;
    let e = error(env.download_range("/x", 9, None, None)).await;
    assert_eq!(e.code(), Some(tonic::Code::InvalidArgument));
}

/// A filesystem refuses to seek past its largest file: past the end of this
/// one, so nothing. Within it, the error stands.
#[tokio::test]
async fn a_refused_seek_is_the_end_only_past_the_file() {
    let reads = |offset, _| match offset {
        0 => sends(0, b"a"),
        _ => fail(tonic::Status::invalid_argument("os error 22")),
    };
    let (env, _) = ranged(1 << 20, reads, same).await;
    let past = env.download_range("/x", 1 << 50, None, None).await;
    assert_eq!(past.unwrap(), b"");
    let empty = |offset, _| match offset {
        0 => sends(0, b""),
        _ => fail(tonic::Status::invalid_argument("os error 22")),
    };
    let (empty, _) = ranged(0, empty, same).await;
    let past = empty.download_range("/x", 1 << 50, None, None).await;
    assert_eq!(past.unwrap(), b"");
    let e = error(env.download_range("/x", 1 << 10, None, None)).await;
    assert_eq!(e.code(), Some(tonic::Code::InvalidArgument));
}

/// Every call of a range is made as the user asked for.
#[tokio::test]
async fn a_range_is_read_as_its_user_throughout() {
    let env = guest(
        |method, body| match method {
            "GetCapabilities" => answer(&pb::GetCapabilitiesResponse {
                features: vec![pb::Feature {
                    name: cua_spacesd_client::RUN_AS_FEATURE.into(),
                    supported: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            "ReadFile" => {
                let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
                assert_eq!(r.run_as, "ana");
                sends(r.offset, if r.offset == 0 { b"abc" } else { b"" })
            }
            _ => {
                let r: pb::StatRequest = prost::Message::decode(body).unwrap();
                assert_eq!(r.run_as, "ana");
                answer(&pb::StatResponse {
                    entry: Some(Default::default()),
                })
            }
        },
        same,
    )
    .await;
    let got = env.download_range("/x", 1, None, Some("ana")).await;
    assert_eq!(got.unwrap(), b"bc");
}

/// Offsets that would pass the largest one there is are refused, not wrapped.
#[tokio::test]
async fn a_download_past_the_largest_offset_is_refused() {
    for at in [u64::MAX, u64::MAX - 3] {
        let env = guest(
            move |_, _| Answer {
                messages: vec![chunk(at, b"12345678")],
                again: 0,
                then: Then::Fail(tonic::Status::unavailable("gone")),
            },
            same,
        )
        .await;
        let options = DownloadOptions {
            offset: at,
            ..Default::default()
        };
        let mut got = Vec::new();
        is_protocol(&error(env.download_with("/x", options, &mut got)).await);
        assert!(got.is_empty());
    }
}

/// A sink whose first write fails in a way that looks like a dropped
/// connection.
#[derive(Debug, Default)]
struct Failing {
    failed: bool,
    got: Vec<u8>,
}

impl cua_spacesd_client::DownloadSink for Failing {
    async fn write(&mut self, chunk: Bytes) -> Result<()> {
        if !std::mem::replace(&mut self.failed, true) {
            return Err(Error::Transport("the sink is gone".into()));
        }
        self.got.extend_from_slice(&chunk);
        Ok(())
    }
}

#[tokio::test]
async fn a_download_never_continues_past_bytes_its_sink_lost() {
    let env = guest(
        |_, body| {
            let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
            let data = &b"abcdef"[r.offset as usize..];
            let first = &data[..data.len().min(3)];
            Answer {
                messages: vec![
                    chunk(r.offset, first),
                    read(Read::End(pb::ReadFileEnd::default())),
                ],
                again: 0,
                then: Then::End,
            }
        },
        same,
    )
    .await;
    let mut sink = Failing::default();
    let e = error(env.download_with("/x", Default::default(), &mut sink)).await;
    assert!(e.to_string().contains("the sink is gone"), "{e:?}");
    assert!(sink.got.is_empty());
}

/// One byte per call, then the connection drops: every attempt moves on.
#[tokio::test]
async fn a_download_cut_more_often_than_its_attempts_still_completes() {
    const FILE: &[u8] = b"0123456789abcdefghij";
    let cut = Then::Fail(tonic::Status::unavailable("cut"));
    let env = guest(
        move |_, body| {
            let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
            match FILE.get(r.offset as usize) {
                Some(b) => Answer {
                    messages: vec![chunk(r.offset, &[*b])],
                    again: 0,
                    then: cut.clone(),
                },
                None => Answer {
                    messages: vec![read(Read::End(pb::ReadFileEnd::default()))],
                    again: 0,
                    then: Then::End,
                },
            }
        },
        |o| {
            o.retry(RetryPolicy {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(1),
            })
        },
    )
    .await;
    assert_eq!(&env.download("/x").await.unwrap()[..], FILE);
}

/// The same drop at the same byte every time does run out of attempts.
#[tokio::test]
async fn a_download_that_stands_still_gives_up() {
    let env = guest(
        |_, body| {
            let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
            Answer {
                messages: if r.offset == 0 {
                    vec![chunk(0, b"1234")]
                } else {
                    vec![]
                },
                again: 0,
                then: Then::Fail(tonic::Status::unavailable("cut")),
            }
        },
        |o| {
            o.retry(RetryPolicy {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(1),
            })
        },
    )
    .await;
    let e = error(env.download("/x")).await;
    assert!(e.is_retryable(), "{e:?}");
}

/// The guest's file as each request finds it: its size and when it was
/// written.
fn file(size: u64, written: i64) -> Read {
    Read::Entry(pb::EntryInfo {
        path: "/x".into(),
        size,
        modified_at: Some(pbjson_types::Timestamp {
            seconds: written,
            nanos: 0,
        }),
        ..Default::default()
    })
}

/// A download is cut after `1234`; when it goes on, the path holds what
/// `then` says.
async fn cut_then(then: Read, rest: &'static [u8]) -> SpacesdClient {
    guest(
        move |_, body| {
            let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
            if r.offset == 0 {
                return Answer {
                    messages: vec![read(file(8, 1)), chunk(0, b"1234")],
                    again: 0,
                    then: Then::Fail(tonic::Status::unavailable("cut")),
                };
            }
            let mut messages = vec![read(then.clone())];
            if !rest.is_empty() {
                messages.push(chunk(r.offset, rest));
            }
            messages.push(read(Read::End(pb::ReadFileEnd::default())));
            Answer {
                messages,
                again: 0,
                then: Then::End,
            }
        },
        same,
    )
    .await
}

#[tokio::test]
async fn a_download_never_joins_two_versions_of_a_file() {
    // Replaced by other bytes of the same length, and cut short.
    for (now, rest) in [
        (file(8, 2), &b"WXYZ"[..]),
        (file(4, 2), b""),
        (file(0, 2), b""),
    ] {
        let e = error(cut_then(now, rest).await.download("/x")).await;
        is_protocol(&e);
        assert!(e.to_string().contains("/x changed"), "{e}");
    }
    // The same file, and one that grew at its end.
    for now in [file(8, 1), file(9, 2)] {
        let got = cut_then(now, b"5678").await.download("/x").await.unwrap();
        assert_eq!(&got[..], b"12345678");
    }
}

/// A guest's file that uploads append to as they arrive, as cua-spacesd does.
#[derive(Default)]
struct Appended {
    file: Vec<u8>,
    /// The uploads begun, and how much of each arrived.
    uploads: std::collections::BTreeMap<String, u64>,
    begun: Vec<String>,
}

/// A guest that takes the first chunk of an append and loses the answer; with
/// `restart` it also forgets the upload. A `WriteFile` stream breaks after
/// four bytes.
async fn appending(restart: bool) -> (SpacesdClient, Arc<std::sync::Mutex<Appended>>) {
    let state = Arc::new(std::sync::Mutex::new(Appended::default()));
    let (guests, lost) = (state.clone(), std::sync::atomic::AtomicBool::new(false));
    let env = guest(
        move |method, body| {
            let mut s = guests.lock().unwrap();
            match method {
                "WriteFile" => {
                    s.file.extend_from_slice(b"1234");
                    fail(tonic::Status::unavailable("cut"))
                }
                "BeginUpload" => {
                    let r: pb::BeginUploadRequest = prost::Message::decode(body).unwrap();
                    s.begun.push(r.upload_id.clone());
                    answer(&pb::BeginUploadResponse {
                        received_bytes: *s.uploads.entry(r.upload_id.clone()).or_default(),
                        upload_id: r.upload_id,
                        ..Default::default()
                    })
                }
                "UploadChunk" => {
                    let r: pb::UploadChunkRequest = prost::Message::decode(body).unwrap();
                    let Some(held) = s.uploads.get_mut(&r.upload_id) else {
                        return fail(status_with_reason(
                            tonic::Code::NotFound,
                            pb::ErrorReason::SessionNotFound,
                            "no such upload",
                            [],
                        ));
                    };
                    let new = r.offset == *held;
                    *held = (*held).max(r.offset + r.data.len() as u64);
                    let received_bytes = *held;
                    if new {
                        s.file.extend_from_slice(&r.data);
                    }
                    if !lost.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        if restart {
                            s.uploads.clear();
                        }
                        return fail(tonic::Status::unavailable("cut"));
                    }
                    answer(&pb::UploadChunkResponse {
                        received_bytes,
                        ..Default::default()
                    })
                }
                "CommitUpload" => {
                    let r: pb::CommitUploadRequest = prost::Message::decode(body).unwrap();
                    s.uploads.remove(&r.upload_id);
                    answer(&pb::CommitUploadResponse {
                        sha256: r.sha256,
                        ..Default::default()
                    })
                }
                _ => answer(&pb::GetCapabilitiesResponse::default()),
            }
        },
        same,
    )
    .await;
    (env, state)
}

#[tokio::test]
async fn an_interrupted_append_adds_its_bytes_once() {
    let append = || UploadOptions {
        mode: pb::WriteMode::Append,
        chunk_size: 4,
        ..Default::default()
    };
    let (env, guest) = appending(false).await;
    env.upload("/x", "12345678", append()).await.unwrap();
    assert_eq!(guest.lock().unwrap().file, b"12345678");
    // The same bytes again are another append, not the first one resumed.
    env.upload("/x", "12345678", append()).await.unwrap();
    {
        let s = guest.lock().unwrap();
        assert_eq!(s.file, b"1234567812345678");
        assert_eq!(s.begun.len(), 2);
        assert_ne!(s.begun[0], s.begun[1]);
    }
    // A guest that forgot the upload can't say what it added.
    let (env, guest) = appending(true).await;
    let e = error(env.upload("/x", "12345678", append())).await;
    assert!(!e.is_retryable(), "{e:?}");
    assert_eq!(guest.lock().unwrap().file, b"1234");
}

fn resumable() -> UploadOptions {
    UploadOptions {
        resumable: Some(true),
        chunk_size: 4,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_upload_the_guest_does_not_take_ends() {
    // It says it took the chunk, and holds nothing.
    let env = guest(
        |method, _| match method {
            "BeginUpload" => answer(&pb::BeginUploadResponse::default()),
            "UploadChunk" => answer(&pb::UploadChunkResponse::default()),
            _ => answer(&pb::GetCapabilitiesResponse::default()),
        },
        same,
    )
    .await;
    is_protocol(&error(env.upload("/x", "12345678", resumable())).await);

    // It takes one chunk, then wants to start again, every time.
    let env = guest(
        |method, body| match method {
            "BeginUpload" => answer(&pb::BeginUploadResponse::default()),
            "UploadChunk" => {
                let r: pb::UploadChunkRequest = prost::Message::decode(body).unwrap();
                if r.offset == 0 {
                    return answer(&pb::UploadChunkResponse {
                        received_bytes: 4,
                        ..Default::default()
                    });
                }
                fail(status_with_reason(
                    tonic::Code::FailedPrecondition,
                    pb::ErrorReason::OffsetMismatch,
                    "again",
                    [("expected_offset".to_string(), "0".to_string())],
                ))
            }
            _ => answer(&pb::GetCapabilitiesResponse::default()),
        },
        same,
    )
    .await;
    is_protocol(&error(env.upload("/x", "12345678", resumable())).await);
}

#[tokio::test]
async fn an_upload_stream_the_guest_does_not_read_ends() {
    let stream = || UploadOptions {
        resumable: Some(false),
        ..Default::default()
    };
    let big = vec![7u8; 12 << 20];
    // It never answers.
    let env = guest(
        |method, _| match method {
            "WriteFile" => hang(),
            _ => answer(&pb::GetCapabilitiesResponse::default()),
        },
        |o| o.call_timeout(Duration::from_millis(100)),
    )
    .await;
    is_timeout(&error(env.upload("/x", big.clone(), stream())).await);
    // It answers at once, and takes nothing.
    for (reply, refused) in [
        (fail(tonic::Status::permission_denied("no")), true),
        (answer(&pb::WriteFileResponse::default()), false),
    ] {
        let env = guest(
            move |method, _| match method {
                "WriteFile" => reply.clone(),
                _ => answer(&pb::GetCapabilitiesResponse::default()),
            },
            |o| o.call_timeout(Duration::from_millis(500)),
        )
        .await;
        let e = error(env.upload("/x", big.clone(), stream())).await;
        assert_eq!(matches!(e, Error::PermissionDenied(_)), refused, "{e:?}");
    }
}

#[tokio::test]
async fn a_listing_that_never_ends_is_refused() {
    let page = |entries: usize, next: &str| {
        answer(&pb::ListDirResponse {
            entries: vec![pb::EntryInfo::default(); entries],
            next_page_token: next.into(),
        })
    };
    // Empty pages, the same page, and always one more.
    let env = guest(
        move |_, body| {
            let r: pb::ListDirRequest = prost::Message::decode(body).unwrap();
            let n: u64 = r.page_token.parse().unwrap_or(0);
            match r.path.as_str() {
                "/empty" => page(0, &(n + 1).to_string()),
                "/same" => page(1, "1"),
                _ => page(100_000, &(n + 1).to_string()),
            }
        },
        same,
    )
    .await;
    for path in ["/empty", "/same", "/more"] {
        is_protocol(&error(env.list_dir(path, 1)).await);
    }
}

// ---- the bulk lane -----------------------------------------------------

#[cfg(unix)]
mod bulk {
    use super::*;
    use cua_proto::bulk::{Header, SLOT_BYTES};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// The lane's file with `header`, `slots` of content bytes `b'S'`.
    fn disk(dir: &std::path::Path, header: &Header, bytes: u64) -> std::path::PathBuf {
        let path = dir.join("bulk.img");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.set_len(bytes).unwrap();
        file.write_all_at(&header.encode(), 0).unwrap();
        path
    }

    fn capabilities(h: &Header) -> Answer {
        answer(&pb::GetCapabilitiesResponse {
            bulk: Some(pb::BulkLane {
                id: h.id.to_vec(),
                slots: h.slots,
                slot_bytes: h.slot_bytes,
                data_offset: h.data_offset,
            }),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_layout_that_overflows_or_is_huge_is_no_lane() {
        for (slots, slot_bytes, data_offset) in [
            // The disk would end past u64::MAX, at a small wrapped size.
            (64, 1 << 58, 1 << 20),
            (1, 4096, u64::MAX - 4095),
            // A window of a terabyte.
            (1, 1 << 40, 4096),
        ] {
            let mut header = Header::new([3; 16]);
            (header.slots, header.slot_bytes, header.data_offset) =
                (slots, slot_bytes, data_offset);
            let dir = tempfile::tempdir().unwrap();
            let bytes = slot_bytes.checked_mul(u64::from(slots));
            let sparse = bytes.filter(|b| *b == 1 << 40).unwrap_or(1 << 20) + (1 << 20);
            let path = disk(dir.path(), &header, sparse);
            let env = guest(move |_, _| capabilities(&header), same).await;
            assert!(!env.attach_bulk(&path).await, "{header:?}");
        }
    }

    /// A guest with a lane whose windows report `read(offset, length)`
    /// bytes, of a file of `size`; without a slot it serves one byte per
    /// offset (`offset % 251`).
    async fn lane(
        dir: &std::path::Path,
        size: u64,
        read_bytes: impl Fn(u64, u64) -> u64 + Send + Sync + 'static,
    ) -> SpacesdClient {
        lane_to(dir, size, |_| 1, read_bytes).await
    }

    /// [`lane`], to a file last written at `written(offset)` when that offset
    /// is read.
    async fn lane_to(
        dir: &std::path::Path,
        size: u64,
        written: impl Fn(u64) -> i64 + Send + Sync + 'static,
        read_bytes: impl Fn(u64, u64) -> u64 + Send + Sync + 'static,
    ) -> SpacesdClient {
        let header = Header::new([5; 16]);
        let path = disk(dir, &header, header.disk_bytes());
        let slots = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let env = guest(
            move |method, body| {
                if method == "GetCapabilities" {
                    return capabilities(&header);
                }
                let r: pb::ReadFileRequest = prost::Message::decode(body).unwrap();
                let entry = read(file(size, written(r.offset)));
                let content = |n: u64| -> Vec<u8> {
                    (r.offset..r.offset + n).map(|i| (i % 251) as u8).collect()
                };
                let mut messages = vec![entry];
                let mut end = pb::ReadFileEnd::default();
                if r.bulk_slot > 0 {
                    end.bytes_read = read_bytes(r.offset, r.length);
                    let data = content(end.bytes_read.min(SLOT_BYTES));
                    slots
                        .write_all_at(&data, header.slot_offset(r.bulk_slot - 1))
                        .unwrap();
                    end.sha256 = hex::encode(Sha256::digest(&data));
                } else {
                    let mut at = 0;
                    for part in content(size - r.offset).chunks(1 << 20) {
                        messages.push(chunk(r.offset + at, part));
                        at += part.len() as u64;
                    }
                }
                messages.push(read(Read::End(end)));
                Answer {
                    messages,
                    again: 0,
                    then: Then::End,
                }
            },
            same,
        )
        .await;
        assert!(env.attach_bulk(&path).await);
        env
    }

    #[track_caller]
    fn is_the_file(got: &[u8], size: u64) {
        assert_eq!(got.len() as u64, size);
        assert!(got.iter().zip(0u64..).all(|(b, i)| *b == (i % 251) as u8));
    }

    #[tokio::test]
    async fn a_window_longer_than_asked_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        // More than the slot holds, and more than the rest of the range.
        for extra in [SLOT_BYTES, 1] {
            let sub = dir.path().join(extra.to_string());
            std::fs::create_dir(&sub).unwrap();
            let env = lane(&sub, 3 << 20, move |_, len| len.saturating_add(extra)).await;
            let options = DownloadOptions {
                length: 3 << 20,
                ..Default::default()
            };
            let mut got = Vec::new();
            env.download_with("/x", options, &mut got).await.unwrap();
            is_the_file(&got, 3 << 20);
        }
    }

    #[tokio::test]
    async fn a_short_window_leaves_no_gap() {
        let dir = tempfile::tempdir().unwrap();
        let size = 3 * SLOT_BYTES + 5;
        // The second window is cut short while the third is on its way.
        let cut = move |offset: u64, len: u64| {
            let left = len.min(size - offset);
            if offset == SLOT_BYTES { left - 7 } else { left }
        };
        let env = lane(dir.path(), size, cut).await;
        is_the_file(&env.download("/x").await.unwrap(), size);
    }

    #[tokio::test]
    async fn the_windows_of_a_download_are_of_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let size = 2 * SLOT_BYTES;
        let written = |offset| if offset < SLOT_BYTES { 1 } else { 2 };
        let whole = move |offset, len: u64| len.min(size - offset);
        let env = lane_to(dir.path(), size, written, whole).await;
        let e = error(env.download("/x")).await;
        is_protocol(&e);
        assert!(e.to_string().contains("/x changed"), "{e}");
    }

    #[tokio::test]
    async fn a_download_through_the_lane_ends_with_its_sink() {
        let dir = tempfile::tempdir().unwrap();
        let size = 2 * SLOT_BYTES;
        let env = lane(dir.path(), size, move |offset, len| len.min(size - offset)).await;
        let mut sink = Failing::default();
        let e = error(env.download_with("/x", Default::default(), &mut sink)).await;
        assert!(e.to_string().contains("the sink is gone"), "{e:?}");
        assert!(sink.got.is_empty());
    }

    /// A guest that stored other bytes than it was sent: its answer names
    /// them, over the lane and over the network alike.
    #[tokio::test]
    async fn an_upload_the_guest_stored_as_other_bytes_is_not_a_success() {
        let dir = tempfile::tempdir().unwrap();
        let header = Header::new([9; 16]);
        let path = disk(dir.path(), &header, header.disk_bytes());
        let stored = hex::encode(Sha256::digest(b"other bytes"));
        let (commits, aborts) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let (committed, aborted) = (commits.clone(), aborts.clone());
        let env = guest(
            move |method, body| match method {
                "GetCapabilities" => capabilities(&header),
                "BeginUpload" => answer(&pb::BeginUploadResponse {
                    upload_id: "u".into(),
                    ..Default::default()
                }),
                "UploadChunk" => {
                    let r: pb::UploadChunkRequest = prost::Message::decode(body).unwrap();
                    answer(&pb::UploadChunkResponse {
                        received_bytes: r.offset + r.bulk_len + r.data.len() as u64,
                        ..Default::default()
                    })
                }
                "CommitUpload" => {
                    committed.fetch_add(1, Ordering::SeqCst);
                    answer(&pb::CommitUploadResponse {
                        sha256: stored.clone(),
                        ..Default::default()
                    })
                }
                "AbortUpload" => {
                    aborted.fetch_add(1, Ordering::SeqCst);
                    answer(&pb::AbortUploadResponse::default())
                }
                _ => answer(&pb::WriteFileResponse {
                    sha256: stored.clone(),
                    ..Default::default()
                }),
            },
            same,
        )
        .await;
        assert!(env.attach_bulk(&path).await);
        let upload = env.upload("/x", vec![7u8; 9 << 20], UploadOptions::default());
        let e = error(upload).await;
        assert!(matches!(e, Error::ChecksumMismatch { .. }), "{e:?}");
        assert_eq!(aborts.load(Ordering::SeqCst), 1, "the lane was used");
        assert_eq!(commits.load(Ordering::SeqCst), 1);
    }
}
