// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The niri IPC transport: socket attestation, requests and the serde subset of
//! niri's replies.

use super::*;

pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

fn attested_connection(deadline: Instant) -> Result<UnixStream> {
    crate::session::current()
        .connect_ipc(crate::session::Compositor::Niri, time_remaining(deadline)?)
}

pub(in crate::wayland) fn attested_wayland_socket() -> Result<UnixStream> {
    anyhow::ensure!(
        crate::session::native_is(crate::session::Compositor::Niri),
        "niri session unproven"
    );
    crate::session::wayland_socket_with_timeout(time_remaining(
        crate::interaction::operation_deadline(QUERY_TIMEOUT),
    )?)
}

/// IPC to the recognised niri process. One value serves one action: its
/// requests share one attested connection.
pub(crate) type AttestedIpc = Ipc<fn(Instant) -> Result<UnixStream>>;

pub(crate) fn ipc() -> AttestedIpc {
    Ipc {
        connect: attested_connection,
        timeout: QUERY_TIMEOUT,
        lines: None,
    }
}

// ── IPC transport ────────────────────────────────────────────────────────────

fn time_remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "niri IPC timed out").into());
    }
    Ok(remaining)
}

impl IpcLines {
    pub(super) fn send(&mut self, line: &str, deadline: Instant) -> Result<()> {
        self.stream
            .set_write_timeout(Some(time_remaining(deadline)?))?;
        self.stream.write_all(line.as_bytes())?;
        self.stream.write_all(b"\n")?;
        Ok(())
    }

    /// The next complete line, or `None` once `deadline` passes first.
    fn exchange(&mut self, request: &str, deadline: Instant) -> Result<serde_json::Value> {
        self.send(request, deadline)?;
        self.reply(deadline)
    }

    /// The reply line to the request sent last.
    fn reply(&mut self, deadline: Instant) -> Result<serde_json::Value> {
        let line = self.next(deadline)?.ok_or_else(|| {
            anyhow::Error::from(io::Error::new(
                io::ErrorKind::TimedOut,
                "niri IPC reply timed out",
            ))
        })?;
        serde_json::from_slice(&line).context("invalid niri IPC JSON")
    }
}

/// The successful payload of a reply, or niri's own error text.
pub(super) fn reply_ok(request: &str, reply: serde_json::Value) -> Result<serde_json::Value> {
    let serde_json::Value::Object(mut reply) = reply else {
        bail!("unexpected niri reply to {request}");
    };
    if let Some(error) = reply.remove("Err") {
        bail!(
            "niri refused {request}: {}",
            error
                .as_str()
                .map_or_else(|| error.to_string(), str::to_owned)
        );
    }
    reply
        .remove("Ok")
        .with_context(|| format!("unexpected niri reply to {request}"))
}

/// The niri IPC requests this adapter reads.
#[derive(Clone, Copy, Debug)]
pub(super) enum Request {
    Version,
    Windows,
    Workspaces,
    Outputs,
    FocusedWindow,
    OverviewState,
    KeyboardLayouts,
}

pub(crate) struct Ipc<C> {
    pub(super) connect: C,
    /// The deadline of each request and its reply.
    pub(super) timeout: Duration,
    /// The connection earlier requests used. A connected socket keeps its
    /// peer, so it stays attested; niri answers one connection's requests
    /// in order. A failed exchange drops it, so a late reply is never read
    /// as the answer to a later request.
    pub(super) lines: Option<IpcLines>,
}

/// Acquiring focus precedes target validation. Neither this step nor
/// restoring focus is a user-input event on an already validated loan.
enum Change<'a> {
    Focus(&'a crate::interaction::ForegroundPermit),
    Manage,
    Restore(Instant),
}

impl<C: FnMut(Instant) -> Result<UnixStream>> Ipc<C> {
    fn connection(&mut self, deadline: Instant) -> Result<IpcLines> {
        match self.lines.take() {
            Some(lines) => Ok(lines),
            None => Ok(IpcLines::new((self.connect)(deadline)?)),
        }
    }

    /// A read-only request; a failure is final.
    pub(super) fn query<T: DeserializeOwned>(&mut self, request: Request) -> Result<T> {
        let deadline = interaction::operation_deadline(self.timeout);
        self.query_until(request, deadline)
    }

    pub(super) fn query_until<T: DeserializeOwned>(
        &mut self,
        request: Request,
        deadline: Instant,
    ) -> Result<T> {
        let name = format!("{request:?}");
        let name = name.as_str();
        let mut lines = self.connection(deadline)?;
        let reply = lines
            .exchange(&format!("\"{name}\""), deadline)
            .with_context(|| format!("niri IPC {name} failed"))?;
        self.lines = Some(lines);
        let mut payload = reply_ok(name, reply)?;
        let value = payload
            .get_mut(name)
            .map(serde_json::Value::take)
            .with_context(|| format!("niri reply to {name} has no {name}"))?;
        serde_json::from_value(value).with_context(|| format!("invalid niri {name} reply"))
    }

    pub(super) fn focus(
        &mut self,
        permit: &crate::interaction::ForegroundPermit,
        id: u64,
    ) -> Result<()> {
        self.send_action(focus_window_action(id), Change::Focus(permit))
    }

    pub(super) fn manage(&mut self, action: serde_json::Value) -> Result<()> {
        self.send_action(action, Change::Manage)
    }

    pub(super) fn restore_action(
        &mut self,
        action: serde_json::Value,
        cleanup: Instant,
    ) -> Result<()> {
        self.send_action(action, Change::Restore(cleanup))
    }

    /// Never retry a timed out action. The compositor may have applied it.
    fn send_action(&mut self, action: serde_json::Value, change: Change<'_>) -> Result<()> {
        let deadline = match change {
            Change::Restore(cleanup) => cleanup,
            _ => interaction::operation_deadline(self.timeout),
        };
        let request = serde_json::json!({ "Action": action }).to_string();
        let mut lines = self.connection(deadline)?;
        let send = || {
            time_remaining(deadline)?;
            crate::wayland::queue_line(&lines.stream, &request)
        };
        match change {
            Change::Focus(permit) => {
                permit.check()?;
                crate::input::action::activate(send)??;
            }
            Change::Manage => crate::input::action::admit(send)??,
            Change::Restore(..) => send()?,
        }
        let reply = lines
            .reply(deadline)
            .context("niri action outcome is unknown")?;
        self.lines = Some(lines);
        match reply_ok(&request, reply)? {
            serde_json::Value::String(handled) if handled == "Handled" => Ok(()),
            other => bail!("unexpected niri reply to {request}: {other}"),
        }
    }

    pub(super) fn focused_window(&mut self) -> Result<Option<IpcWindow>> {
        self.query(Request::FocusedWindow)
    }

    /// One snapshot of the layout, its four requests sharing one deadline.
    pub(super) fn scene(&mut self) -> Result<Scene> {
        self.scene_until(interaction::operation_deadline(self.timeout))
    }

    pub(super) fn scene_until(&mut self, deadline: Instant) -> Result<Scene> {
        let windows = self.query_until(Request::Windows, deadline)?;
        let workspaces = self.query_until(Request::Workspaces, deadline)?;
        let outputs = self.query_until(Request::Outputs, deadline)?;
        let overview: Overview = self.query_until(Request::OverviewState, deadline)?;
        Ok(Scene {
            windows,
            workspaces,
            outputs,
            overview_open: overview.is_open,
        })
    }
}

// ── Replies ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct IpcWindow {
    pub(crate) id: u64,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) app_id: Option<String>,
    pub(crate) pid: Option<i32>,
    pub(super) workspace_id: Option<u64>,
    pub(crate) is_focused: bool,
    /// Older IPC versions cannot prove that a resize leaves the tiling tree alone.
    #[serde(default)]
    pub(super) is_floating: bool,
    /// When the window last had focus; absent on older releases.
    #[serde(default)]
    pub(super) focus_timestamp: Option<IpcTimestamp>,
    /// Added in niri 25.08; absent on older releases.
    #[serde(default)]
    pub(crate) layout: Option<IpcLayout>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IpcTimestamp {
    secs: u64,
    nanos: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct IpcLayout {
    pub(super) pos_in_scrolling_layout: Option<(u64, u64)>,
    pub(super) tile_size: (f64, f64),
    pub(crate) window_size: (i32, i32),
    pub(crate) tile_pos_in_workspace_view: Option<(f64, f64)>,
    pub(crate) window_offset_in_tile: (f64, f64),
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(super) struct IpcWorkspace {
    pub(super) id: u64,
    pub(super) output: Option<String>,
    pub(super) is_active: bool,
    pub(super) is_focused: bool,
    pub(super) active_window_id: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(super) struct IpcOutput {
    pub(super) name: String,
    pub(super) modes: Vec<IpcMode>,
    pub(super) current_mode: Option<usize>,
    pub(super) logical: Option<IpcLogical>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub(super) struct IpcMode {
    pub(super) width: u32,
    pub(super) height: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(super) struct IpcLogical {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) scale: f64,
    pub(super) transform: String,
}

#[derive(Deserialize)]
pub(super) struct Overview {
    pub(super) is_open: bool,
}

#[derive(Deserialize)]
pub(super) struct KeyboardLayouts {
    pub(super) names: Vec<String>,
    pub(super) current_idx: u32,
}

/// wl_output transform number of a niri transform name.
pub(super) fn transform_code(name: &str) -> Result<u32> {
    Ok(match name {
        "Normal" => 0,
        "90" => 1,
        "180" => 2,
        "270" => 3,
        "Flipped" => 4,
        "Flipped90" => 5,
        "Flipped180" => 6,
        "Flipped270" => 7,
        other => bail!("unknown niri output transform {other:?}"),
    })
}

pub(super) fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
}

impl IpcLogical {
    pub(super) fn checked(&self) -> Result<&Self> {
        if !self.scale.is_finite()
            || self.scale <= 0.0
            || !valid_dimensions(self.width, self.height)
        {
            bail!("invalid niri output geometry");
        }
        Ok(self)
    }
}

impl IpcOutput {
    /// The output's size in niri's pointer space. Absolute virtual-pointer
    /// motion uses Smithay's output geometry, which rounds `mode / scale` up,
    /// while IPC truncates it (1280 px at 1.5 is 853 in IPC, 854 here).
    pub(super) fn pointer_rect(&self) -> Result<Option<Rect>> {
        let Some(logical) = &self.logical else {
            return Ok(None);
        };
        let logical = logical.checked()?;
        let mode = self
            .current_mode
            .and_then(|index| self.modes.get(index))
            .with_context(|| format!("niri output {} has no current mode", self.name))?;
        let (width, height) = super::super::logical_output_size(
            (mode.width, mode.height),
            transform_code(&logical.transform)?,
        );
        let width = (f64::from(width) / logical.scale).ceil();
        let height = (f64::from(height) / logical.scale).ceil();
        if !(1.0..=f64::from(u32::MAX)).contains(&width)
            || !(1.0..=f64::from(u32::MAX)).contains(&height)
        {
            bail!("invalid niri output mode");
        }
        Ok(Some(Rect {
            x: logical.x,
            y: logical.y,
            width: width as u32,
            height: height as u32,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn niri_socket_discovery_and_window_enumeration() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        // Run each case with a fresh desktop classification and compositor pin.
        if let Ok(expected) = std::env::var("CUA_TEST_NIRI_EXPECTED") {
            assert_eq!(
                crate::session::native_is(crate::session::Compositor::Niri),
                expected == "niri"
            );
            if expected == "niri" {
                let tools = crate::tools::build_registry();
                let empty = tools.invoke("list_windows", json!({})).await;
                assert_ne!(empty.is_error, Some(true), "{empty:?}");
                assert_eq!(
                    empty.structured_content.as_ref().unwrap()["windows"],
                    json!([]),
                    "{empty:?}"
                );
                let failed = tools.invoke("list_windows", json!({})).await;
                assert_eq!(failed.is_error, Some(true), "{failed:?}");
                let error = failed.structured_content.unwrap();
                assert_eq!(error["error"], "window_enumeration_failed");
                assert_eq!(
                    error["message"],
                    "niri window enumeration unavailable: niri refused Windows: unavailable"
                );
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path();
        let _display = UnixListener::bind(runtime.join("wayland-7")).unwrap();
        let _decoy = UnixListener::bind(runtime.join("niri.wayland-7.0.sock")).unwrap();
        let run = |expected: &str, explicit: Option<&str>, extra: &[(&str, &str)]| {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "wayland::niri::ipc::tests::niri_socket_discovery_and_window_enumeration",
                ])
                .env_clear()
                .env("HOME", runtime)
                .env("CUA_TEST_NIRI_EXPECTED", expected)
                .env("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
                .env("WAYLAND_DISPLAY", "wayland-7")
                .env("XDG_RUNTIME_DIR", runtime);
            if let Some(ld_library_path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", ld_library_path);
            }
            if let Some(name) = explicit {
                child.env("NIRI_SOCKET", runtime.join(name));
            }
            for (key, value) in extra {
                child.env(key, value);
            }
            let result = child.output().unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
        };
        run("other", None, &[]);
        let ipc =
            UnixListener::bind(runtime.join(format!("niri.wayland-7.{}.sock", std::process::id())))
                .unwrap();
        run("other", Some("missing.sock"), &[]);

        // Let the discovered compositor report an empty scene, then refuse,
        // including when a stale Hyprland signature and desktop name are set.
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut fake = Fake::default();
                for stream in ipc.incoming() {
                    let stream = stream.unwrap();
                    let mut refused = false;
                    // Peer checks connect without sending a request.
                    for request in BufReader::new(&stream).lines() {
                        let request = request.unwrap();
                        if fake.requests.contains(&request) {
                            writeln!(&stream, "{}", json!({"Err":"unavailable"})).unwrap();
                            refused = true;
                            break;
                        }
                        writeln!(&stream, "{}", fake.reply(&request)).unwrap();
                    }
                    if refused {
                        break;
                    }
                }
            }
        });
        run("niri", None, &[]);
        run(
            "niri",
            None,
            &[
                ("HYPRLAND_INSTANCE_SIGNATURE", "stale_sig"),
                ("XDG_CURRENT_DESKTOP", "Hyprland"),
            ],
        );
        server.join().unwrap();
    }

    /// A connection whose peer sends `reply` (raw bytes) and then holds it open.
    fn replying(reply: Vec<u8>) -> UnixStream {
        let (client, mut server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _ = server.write_all(&reply);
            std::thread::sleep(Duration::from_secs(2));
        });
        client
    }

    // ── Transport ───────────────────────────────────────────────────────────

    #[test]
    fn stalled_niri_hits_the_deadline_without_a_retry() {
        let mut attempts = 0;
        let mut held = Vec::new();
        let started = Instant::now();
        let error = ipc_with(
            |_| {
                attempts += 1;
                let (client, server) = UnixStream::pair()?;
                held.push(server);
                Ok(client)
            },
            Duration::from_millis(40),
        )
        .query::<Value>(Request::Windows)
        .unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert_eq!(attempts, 1);
        // Bounded by the deadlines, not by the peer; loose for loaded CI.
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn one_action_attests_one_connection_for_all_its_requests() {
        let fake = focus_fixture();
        let mut ipc = fake_ipc(&fake);
        ipc.focused_window().unwrap();
        activate_in(
            &crate::interaction::ForegroundPermit::for_test(),
            &mut ipc,
            7,
            Some(107),
            Duration::from_millis(200),
        )
        .unwrap();
        let fake = fake.lock().unwrap();
        assert_eq!(fake.requests.len(), 5, "{:?}", fake.requests);
        assert_eq!(fake.connections, 1);
    }

    #[test]
    fn an_action_is_never_retried_after_an_ambiguous_timeout() {
        let mut attempts = 0;
        let mut held = Vec::new();
        let error = ipc_with(
            |_| {
                attempts += 1;
                let (client, server) = UnixStream::pair()?;
                held.push(server);
                Ok(client)
            },
            Duration::from_millis(40),
        )
        .focus(&crate::interaction::ForegroundPermit::for_test(), 7)
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.to_string(), "niri action outcome is unknown");
    }

    #[test]
    fn the_four_scene_requests_share_one_deadline() {
        let fake = std::sync::Arc::new(std::sync::Mutex::new(Fake {
            outputs: vec![output("winit", 0, 0, (1280, 720), 1.0, "Normal")],
            ..Fake::default()
        }));
        let slow = fake.clone();
        let mut ipc = ipc_with(
            move |_| {
                let (client, server) = UnixStream::pair()?;
                let fake = slow.clone();
                std::thread::spawn(move || {
                    let mut lines = IpcLines::new(server);
                    while let Ok(Some(line)) = lines.next(Instant::now() + Duration::from_secs(2)) {
                        std::thread::sleep(Duration::from_millis(40));
                        let reply = fake
                            .lock()
                            .unwrap()
                            .reply(std::str::from_utf8(&line).unwrap());
                        if lines
                            .stream
                            .write_all(format!("{reply}\n").as_bytes())
                            .is_err()
                        {
                            return;
                        }
                    }
                });
                Ok(client)
            },
            Duration::from_millis(100),
        );
        ipc.query::<Value>(Request::Windows).unwrap();
        assert!(ipc.scene().is_err());
    }

    #[test]
    fn ordinary_round_trips_use_the_action_deadline_but_cleanup_keeps_its_own() {
        let action = crate::input::action::Action::new(Duration::from_secs(1));
        let _bound = crate::input::action::bind(action.clone());
        let mut deadlines = Vec::new();
        let cleanup = Instant::now() + Duration::from_secs(2);
        {
            let mut ipc = ipc_with(
                |deadline| {
                    deadlines.push(deadline);
                    bail!("no connection")
                },
                Duration::from_secs(5),
            );
            assert!(ipc.query::<Value>(Request::Windows).is_err());
            assert!(ipc
                .focus(&crate::interaction::ForegroundPermit::for_test(), 7)
                .is_err());
            assert!(ipc.scene().is_err());
            action.abandon();
            assert!(ipc.restore_action(focus_window_action(5), cleanup).is_err());
        }
        assert_eq!(
            deadlines,
            vec![
                action.deadline(),
                action.deadline(),
                action.deadline(),
                cleanup
            ]
        );
    }

    #[test]
    fn connection_and_attestation_errors_are_not_retried() {
        let mut attempts = 0;
        let error = ipc_with(
            |_| {
                attempts += 1;
                bail!("NIRI_SOCKET is served by pid 10 but WAYLAND_DISPLAY by pid 20")
            },
            QUERY_TIMEOUT,
        )
        .query::<Value>(Request::Windows)
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(
            error.to_string(),
            "NIRI_SOCKET is served by pid 10 but WAYLAND_DISPLAY by pid 20"
        );
    }

    #[test]
    fn niri_error_text_is_kept_verbatim() {
        let error = ipc_with(
            |_| Ok(replying(b"{\"Err\":\"error parsing request\"}\n".to_vec())),
            QUERY_TIMEOUT,
        )
        .focus(&crate::interaction::ForegroundPermit::for_test(), 7)
        .unwrap_err();
        assert!(error.to_string().ends_with(
            "niri refused {\"Action\":{\"FocusWindow\":{\"id\":7}}}: error parsing request"
        ));
    }

    #[test]
    fn oversize_and_malformed_replies_refuse() {
        let reply = |bytes: Vec<u8>| {
            ipc_with(move |_| Ok(replying(bytes.clone())), QUERY_TIMEOUT)
                .query::<Vec<IpcWindow>>(Request::Windows)
                .unwrap_err()
        };
        let oversize = reply(vec![b' '; IpcLines::MAX_REPLY_BYTES + 1]);
        assert!(format!("{oversize:#}").contains("IPC reply exceeds size limit"));
        let id_as_string =
            br#"{"Ok":{"Windows":[{"id":"7","pid":1,"workspace_id":1,"is_focused":false}]}}
"#;
        assert!(
            format!("{:#}", reply(id_as_string.to_vec())).contains("invalid niri Windows reply")
        );
        let other_variant = b"{\"Ok\":{\"Workspaces\":[]}}\n";
        assert!(format!("{:#}", reply(other_variant.to_vec()))
            .contains("niri reply to Windows has no Windows"));
    }

    #[test]
    fn unknown_fields_are_ignored_and_null_pid_has_no_owner() {
        let mut window = floating(7, 1, (100.0, 60.0), (300, 200));
        window["pid"] = Value::Null;
        window["is_new_in_a_later_release"] = json!({"nested": [1, 2]});
        window["layout"]["also_new"] = json!(true);
        let scene = one_output(vec![window]);
        let window = scene.window(7).unwrap();
        assert_eq!(window.pid, None);
        assert!(window.placement.is_ok());
    }
}
