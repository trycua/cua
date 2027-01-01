//! Trajectories: every `cua do` action is recorded into
//! `~/.cua/trajectories/<machine>/<YYYYMMDD-HHMMSS>/turn_NNN/` in the
//! TrajectoryViewer format (`turn_NNN_agent_response.json` plus an optional
//! `screenshot.png`). `cua trajectory` lists, zips, serves and cleans them.

use crate::util::{self, hint_line, internal, line};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use cua_sdk::CuaError;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

/// `~/.cua/trajectories`.
pub fn root() -> PathBuf {
    util::cua_home().join("trajectories")
}

/// The private record of the running file server ([`ServerState`]).
fn state_file() -> PathBuf {
    util::cua_home().join("trajectory_server.pid")
}

/// A new session directory for `machine`.
pub fn new_session(machine: &str) -> Result<PathBuf, CuaError> {
    let dir = root()
        .join(sanitize(machine))
        .join(util::timestamp("%Y%m%d-%H%M%S"));
    cua_home::create_private_dirs(&dir).map_err(internal)?;
    Ok(dir)
}

fn sanitize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        "unknown".into()
    } else {
        s
    }
}

/// Validates a `--machine` filter before turning it into a directory under
/// [`root`], rejecting empty, dot, and separator inputs instead of letting
/// [`sanitize`] alias them to `"unknown"` or another directory.
fn validate_machine(m: &str) -> Result<String, CuaError> {
    if m.is_empty() || m == "." || m == ".." || m.contains(['/', '\\', ':', '\0']) {
        return Err(CuaError::InvalidArgument(format!(
            "invalid machine name: {m:?}"
        )));
    }
    Ok(sanitize(m))
}

fn next_turn(session: &Path) -> u32 {
    std::fs::read_dir(session)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_prefix("turn_")?
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0)
        + 1
}

/// Creates the next turn's directory. Two commands of one session can run at
/// the same time: the one that finds the number taken goes on to the next.
fn create_turn(session: &Path) -> std::io::Result<(String, PathBuf)> {
    cua_home::create_private_dirs(session)?;
    let mut n = next_turn(session);
    loop {
        let name = format!("turn_{n:03}");
        let dir = session.join(&name);
        match cua_home::create_new_private_dir(&dir) {
            Ok(()) => return Ok((name, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Records one turn, for the owner only: it holds the screen and the text
/// typed.
pub fn record_turn(
    session: &Path,
    action_type: &str,
    params: serde_json::Value,
    screenshot: Option<&[u8]>,
) -> Result<PathBuf, CuaError> {
    let (name, dir) = create_turn(session).map_err(internal)?;
    if let Some(png) = screenshot {
        util::write_private(&dir.join("screenshot.png"), png)?;
    }
    let mut action = serde_json::json!({ "type": action_type });
    if let (Some(a), serde_json::Value::Object(p)) = (action.as_object_mut(), params) {
        a.extend(p);
    }
    let call_id = format!("call_{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
    let now = chrono::Utc::now();
    let v = serde_json::json!({
        "model": "cua-cli",
        "response": {
            "id": format!("resp_{}", now.timestamp_millis()),
            "object": "response",
            "created_at": now.timestamp(),
            "status": "completed",
            "model": "cua-cli",
            "output": [{
                "type": "computer_call",
                "id": call_id,
                "call_id": call_id,
                "action": action,
                "pending_safety_checks": [],
                "status": "completed",
            }],
        },
    });
    util::write_private(
        &dir.join(format!("{name}_agent_response.json")),
        &serde_json::to_vec_pretty(&v)?,
    )?;
    Ok(dir)
}

/// A session as listed.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Session {
    /// Machine name.
    pub machine: String,
    /// Session timestamp.
    pub session: String,
    /// Directory.
    pub path: String,
    /// Recorded turns.
    pub turns: usize,
    /// ISO creation time.
    pub created: String,
}

fn created_of(dir: &Path) -> chrono::NaiveDateTime {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    chrono::NaiveDateTime::parse_from_str(name, "%Y%m%d-%H%M%S").unwrap_or_else(|_| {
        std::fs::metadata(dir)
            .and_then(|m| m.modified())
            .map(|t| chrono::DateTime::<chrono::Local>::from(t).naive_local())
            .unwrap_or_default()
    })
}

/// Subdirectories of `p`. Symlinks are skipped, so listing, zipping and
/// cleaning never reach outside the trajectories directory.
fn sorted_dirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// Sessions, oldest first (optionally of one machine).
pub fn list(machine: Option<&str>) -> Vec<Session> {
    let machines = match machine {
        Some(m) => {
            let Ok(name) = validate_machine(m) else {
                return vec![];
            };
            let dir = root().join(name);
            if !std::fs::symlink_metadata(&dir).is_ok_and(|md| md.is_dir()) {
                return vec![];
            }
            vec![dir]
        }
        None => sorted_dirs(&root()),
    };
    let mut out = vec![];
    for m in machines {
        for s in sorted_dirs(&m) {
            let turns = sorted_dirs(&s)
                .iter()
                .filter(|t| {
                    t.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("turn_"))
                })
                .count();
            out.push(Session {
                machine: m
                    .file_name()
                    .map(|n| n.to_string_lossy().into())
                    .unwrap_or_default(),
                session: s
                    .file_name()
                    .map(|n| n.to_string_lossy().into())
                    .unwrap_or_default(),
                path: s.display().to_string(),
                turns,
                created: created_of(&s).format("%Y-%m-%dT%H:%M:%S").to_string(),
            });
        }
    }
    out
}

// -------------------------------------------------------------------- zip

/// Zips a session directory next to it (`<session>.zip`, deflate, readable
/// by this user only). The session root cannot be a symlink, and symlinks
/// inside it are left out.
pub fn zip_session(session: &Path) -> Result<PathBuf, CuaError> {
    if !std::fs::symlink_metadata(session)
        .map_err(internal)?
        .is_dir()
    {
        return Err(CuaError::InvalidArgument(
            "session path must be a directory".into(),
        ));
    }
    let name = session
        .file_name()
        .ok_or_else(|| CuaError::InvalidArgument("bad session path".into()))?;
    let zip = session.with_file_name(format!("{}.zip", name.to_string_lossy()));
    let mut files = vec![];
    collect_files(session, session, &mut files)?;
    files.sort();
    let mut w = ZipWriter::default();
    for rel in files {
        let data = std::fs::read(session.join(&rel)).map_err(internal)?;
        w.add(&rel.to_string_lossy().replace('\\', "/"), &data)?;
    }
    // Renamed into place: a symlink planted at `zip` is replaced, not followed.
    let parent = zip
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(internal)?;
    tmp.write_all(&w.finish()).map_err(internal)?;
    tmp.persist(&zip).map_err(internal)?;
    Ok(zip)
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CuaError> {
    for e in std::fs::read_dir(dir).map_err(internal)?.flatten() {
        let p = e.path();
        // `DirEntry::file_type` does not follow symlinks.
        let kind = e.file_type().map_err(internal)?;
        if kind.is_dir() {
            collect_files(base, &p, out)?;
        } else if kind.is_file()
            && let Ok(rel) = p.strip_prefix(base)
        {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

/// A minimal ZIP (PKWARE APPNOTE 4.3) writer: deflate entries, no zip64
/// (trajectory sessions are far below 4 GiB).
#[derive(Default)]
pub struct ZipWriter {
    buf: Vec<u8>,
    central: Vec<u8>,
    count: u16,
}

impl ZipWriter {
    /// Adds a file.
    pub fn add(&mut self, name: &str, data: &[u8]) -> Result<(), CuaError> {
        use flate2::{Compression, write::DeflateEncoder};
        let n = name.as_bytes();
        let nlen: u16 = n
            .len()
            .try_into()
            .map_err(|_| internal("file name too long for ZIP"))?;
        let size: u32 = data
            .len()
            .try_into()
            .map_err(|_| internal("file too large for ZIP"))?;
        let count = self
            .count
            .checked_add(1)
            .ok_or_else(|| internal("too many entries for ZIP"))?;
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).map_err(internal)?;
        let comp = enc.finish().map_err(internal)?;
        let csize: u32 = comp
            .len()
            .try_into()
            .map_err(|_| internal("compressed file too large for ZIP"))?;
        let crc = crc32fast::hash(data);
        let offset: u32 = self
            .buf
            .len()
            .try_into()
            .map_err(|_| internal("archive too large for ZIP"))?;
        self.buf
            .len()
            .checked_add(30)
            .and_then(|v| v.checked_add(n.len()))
            .and_then(|v| v.checked_add(comp.len()))
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| internal("archive too large for ZIP"))?;
        self.central
            .len()
            .checked_add(46)
            .and_then(|v| v.checked_add(n.len()))
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| internal("central directory too large for ZIP"))?;
        // DOS time: 1980-01-01 00:00 (deterministic).
        let (time, date) = (0u16, (1u16 << 5) | 1);
        let mut local = vec![];
        local.extend(0x0403_4b50u32.to_le_bytes());
        local.extend(20u16.to_le_bytes()); // version needed
        local.extend(0x0800u16.to_le_bytes()); // UTF-8 names
        local.extend(8u16.to_le_bytes()); // deflate
        local.extend(time.to_le_bytes());
        local.extend(date.to_le_bytes());
        local.extend(crc.to_le_bytes());
        local.extend(csize.to_le_bytes());
        local.extend(size.to_le_bytes());
        local.extend(nlen.to_le_bytes());
        local.extend(0u16.to_le_bytes());
        local.extend(n);
        self.buf.extend(local);
        self.buf.extend(&comp);
        let c = &mut self.central;
        c.extend(0x0201_4b50u32.to_le_bytes());
        c.extend(20u16.to_le_bytes()); // version made by
        c.extend(20u16.to_le_bytes());
        c.extend(0x0800u16.to_le_bytes());
        c.extend(8u16.to_le_bytes());
        c.extend(time.to_le_bytes());
        c.extend(date.to_le_bytes());
        c.extend(crc.to_le_bytes());
        c.extend(csize.to_le_bytes());
        c.extend(size.to_le_bytes());
        c.extend(nlen.to_le_bytes());
        c.extend([0u8; 8]); // extra, comment, disk, internal attrs
        c.extend(0u32.to_le_bytes()); // external attrs
        c.extend(offset.to_le_bytes());
        c.extend(n);
        self.count = count;
        Ok(())
    }

    /// The archive bytes.
    pub fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.buf.len() as u32;
        let cd_size = self.central.len() as u32;
        self.buf.extend(&self.central);
        self.buf.extend(0x0605_4b50u32.to_le_bytes());
        self.buf.extend([0u8; 4]);
        self.buf.extend(self.count.to_le_bytes());
        self.buf.extend(self.count.to_le_bytes());
        self.buf.extend(cd_size.to_le_bytes());
        self.buf.extend(cd_offset.to_le_bytes());
        self.buf.extend(0u16.to_le_bytes());
        self.buf
    }
}

// --------------------------------------------------------------- commands

/// `cua trajectory ls`.
pub fn cmd_ls(machine: Option<String>, json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    if let Some(m) = machine.as_deref() {
        validate_machine(m)?;
    }
    let sessions = list(machine.as_deref());
    if json {
        util::json_line(out, &serde_json::to_value(&sessions)?);
        return Ok(0);
    }
    if sessions.is_empty() {
        match machine {
            Some(m) => line(out, format!("No trajectory sessions found for '{m}'.")),
            None => line(out, "No trajectory sessions found."),
        }
        return Ok(0);
    }
    line(
        out,
        format!(
            "{:<20} {:<18} {:>5}  Created",
            "Computer", "Session", "Turns"
        ),
    );
    line(out, "-".repeat(70));
    for s in sessions {
        line(
            out,
            format!(
                "{:<20} {:<18} {:>5}  {}",
                s.machine, s.session, s.turns, s.created
            ),
        );
    }
    Ok(0)
}

fn resolve(target: Option<&str>) -> Option<PathBuf> {
    if let Some(t) = target
        && Path::new(t).is_dir()
    {
        return Some(PathBuf::from(t));
    }
    let sessions = list(None);
    let pick = match target {
        None => sessions.last(),
        Some(t) => sessions
            .iter()
            .rev()
            .find(|s| s.machine == t)
            .or_else(|| sessions.iter().find(|s| s.session == t)),
    };
    pick.map(|s| PathBuf::from(&s.path))
}

/// `cua trajectory view`: zips the session, serves that one archive on
/// loopback (a detached `cua trajectory serve` process) and opens the
/// hosted viewer, which fetches it with the token in the URL.
pub async fn cmd_view(
    target: Option<String>,
    port: u16,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let Some(session) = resolve(target.as_deref()) else {
        let label = target.map(|t| format!(" for '{t}'")).unwrap_or_default();
        return Err(CuaError::NotFound(format!(
            "no trajectory session found{label}"
        )));
    };
    let zip = zip_session(&session)?;
    stop_server().await?;
    let ServerState {
        port, ref token, ..
    } = start_server(&zip, port)?;
    // Not `localhost`: that can resolve to ::1, where another process may listen.
    let zip_url = format!(
        "http://127.0.0.1:{port}{}?token={token}",
        archive_url_path(&zip)?
    );
    let viewer = format!(
        "https://cua.ai/trajectory-viewer?zip={}",
        url::form_urlencoded::byte_serialize(zip_url.as_bytes()).collect::<String>()
    );
    let machine = session
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ts = session
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    line(out, format!("Serving: {machine}/{ts}"));
    line(out, format!("Viewer:  {viewer}"));
    hint_line(out, "Stop with: cua trajectory stop");
    util::open_browser(&viewer);
    Ok(0)
}

/// What `view` keeps (owner-only) about its file server, so that `stop` can
/// reach that exact server later.
#[derive(serde::Serialize, serde::Deserialize)]
struct ServerState {
    /// Only shown to the user. Never signalled: the system may have given the
    /// number to another process since.
    pid: u32,
    port: u16,
    /// Authorizes reading the archive and shutting the server down. Empty in
    /// a file an older `cua` wrote.
    #[serde(default)]
    token: String,
    /// What the server answers a shutdown with, so that another service on
    /// the same port is never taken for it. Unlike the token it is in no URL.
    #[serde(default)]
    instance: String,
}

/// Starts a detached `cua trajectory serve` for `zip`, records it in
/// [`state_file`] and returns once it listens.
fn start_server(zip: &Path, port: u16) -> Result<ServerState, CuaError> {
    let exe = std::env::current_exe().map_err(internal)?;
    let mut child = std::process::Command::new(exe)
        .args(["trajectory", "serve", "--port", &port.to_string()])
        .arg(zip)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(internal)?;
    let started = hand_over(&mut child, port);
    if started.is_err() {
        // Our own child, not reaped yet: this cannot reach another process.
        let _ = child.kill();
        let _ = child.wait();
    }
    started
}

/// Gives the new server its secrets, waits for the port it listens on and
/// records it.
fn hand_over(child: &mut std::process::Child, port: u16) -> Result<ServerState, CuaError> {
    use std::io::BufRead as _;
    let (token, instance) = (random_token(), random_token());
    // Over stdin: arguments are visible to every user of this computer.
    if let Some(mut stdin) = child.stdin.take() {
        // A server that already failed is reported below.
        let _ = write!(stdin, "{token}\n{instance}\n");
    }
    let mut ready = String::new();
    if let Some(stdout) = child.stdout.take() {
        std::io::BufReader::new(stdout)
            .read_line(&mut ready)
            .map_err(internal)?;
    }
    let port = ready.trim().parse().map_err(|_| {
        CuaError::Runtime(format!(
            "the file server could not listen on 127.0.0.1:{port}; \
             if another program uses that port, pass another one with --port"
        ))
    })?;
    let state = ServerState {
        pid: child.id(),
        port,
        token,
        instance,
    };
    util::write_private(&state_file(), &serde_json::to_vec(&state)?)?;
    Ok(state)
}

/// What [`stop_server`] found.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    /// No server is recorded.
    NoServer,
    /// The recorded server was already gone; its record is removed.
    Stale,
    /// The recorded server (this pid) shut down.
    Stopped(u32),
}

/// `cua trajectory stop`.
pub async fn cmd_stop() -> Result<i32, CuaError> {
    match stop_server().await? {
        Stop::NoServer => crate::errln!("No file server is running."),
        Stop::Stale => crate::errln!("Server was not running (stale state file removed)."),
        Stop::Stopped(pid) => crate::errln!("Stopped file server (pid {pid})."),
    }
    Ok(0)
}

/// Asks the recorded file server to shut down. No process is ever signalled:
/// when it is unclear whether the server still runs, its record stays and
/// this fails.
async fn stop_server() -> Result<Stop, CuaError> {
    let path = state_file();
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Stop::NoServer),
        Err(e) => return Err(internal(e)),
    };
    let stop = match serde_json::from_slice::<ServerState>(&raw) {
        Ok(state) if shut_down(&state).await? => Stop::Stopped(state.pid),
        // Gone, or a damaged file that names no server.
        _ => Stop::Stale,
    };
    // Unless a concurrent `view` has recorded a new server meanwhile.
    if std::fs::read(&path).is_ok_and(|now| now == raw) {
        std::fs::remove_file(&path).map_err(internal)?;
    }
    Ok(stop)
}

/// Shuts the server of `state` down and waits until it stopped listening.
/// `false` when it was already gone, an error when that cannot be told.
async fn shut_down(state: &ServerState) -> Result<bool, CuaError> {
    let unclear = |why: &str| {
        CuaError::Runtime(format!(
            "could not stop the file server on 127.0.0.1:{} (pid {}): {why}. \
             No process was killed. If that pid is `cua trajectory serve`, end it yourself; \
             otherwise delete {}",
            state.port,
            state.pid,
            state_file().display()
        ))
    };
    if !is_listening(state.port).await.map_err(|e| unclear(&e))? {
        return Ok(false);
    }
    if state.token.is_empty() || state.instance.is_empty() {
        return Err(unclear("an older cua started it"));
    }
    let reply = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(STOP_TIMEOUT)
        .build()
        .map_err(internal)?
        .post(format!("http://127.0.0.1:{}{SHUTDOWN_PATH}", state.port))
        .bearer_auth(&state.token)
        .send()
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        // It may have been exiting since the check above.
        Err(e) => match wait_until_closed(state.port).await {
            Ok(true) => return Ok(false),
            _ => return Err(unclear(&format!("no answer ({})", e.without_url()))),
        },
    };
    let same = reply
        .headers()
        .get(INSTANCE_HEADER)
        .is_some_and(|v| v.as_bytes() == state.instance.as_bytes());
    if !same {
        // Another service has the port, so our server no longer listens.
        return Ok(false);
    }
    match wait_until_closed(state.port).await {
        Ok(true) => Ok(true),
        Ok(false) => Err(unclear("it is still listening")),
        Err(e) => Err(unclear(&e)),
    }
}

/// Waits until nothing listens on loopback `port`. `false` when something
/// still does after [`STOP_TIMEOUT`].
async fn wait_until_closed(port: u16) -> Result<bool, String> {
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    while is_listening(port).await? {
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Ok(true)
}

/// Whether anything listens on loopback `port`; the reason when that cannot
/// be told. Only a refused connection proves that nothing does.
async fn is_listening(port: u16) -> Result<bool, String> {
    use std::io::ErrorKind;
    let connect = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port));
    match tokio::time::timeout(STOP_TIMEOUT, connect).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => Ok(false),
        // A listener took this connection and dropped it: it closed just now,
        // or it is another service that resets its clients. Asking again
        // tells which.
        Ok(Err(e))
            if matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(true)
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("no answer".into()),
    }
}

/// Where the file server takes an authenticated `POST` to shut down. The
/// archive's own path has one segment, so the two never meet.
const SHUTDOWN_PATH: &str = "/api/shutdown";

/// Response header naming the server instance that is shutting down.
const INSTANCE_HEADER: &str = "x-cua-trajectory-instance";

/// Longest `stop` waits for each answer of the server.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest a server that is shutting down waits for running downloads.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The only web origin that may read the archive: the hosted viewer.
const VIEWER_ORIGIN: &str = "https://cua.ai";

/// Shortest token `serve` accepts ([`random_token`] makes 43 characters).
const MIN_TOKEN_LEN: usize = 32;

/// A new random token for one `cua trajectory view`.
fn random_token() -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// The URL path `archive` is served at: its percent-encoded file name.
fn archive_url_path(archive: &Path) -> Result<String, CuaError> {
    let name = archive
        .file_name()
        .ok_or_else(|| CuaError::InvalidArgument("bad archive path".into()))?;
    let mut url = url::Url::parse("http://127.0.0.1/").map_err(internal)?;
    url.path_segments_mut()
        .map_err(|()| internal("bad base URL"))?
        .push(&name.to_string_lossy());
    Ok(url.path().to_string())
}

struct ArchiveServer {
    archive: PathBuf,
    url_path: String,
    token: String,
    instance: HeaderValue,
    port: u16,
    /// Turns `true` when the server must shut down.
    stop: tokio::sync::watch::Sender<bool>,
}

/// `cua trajectory serve ARCHIVE`: serves that one file on 127.0.0.1 to the
/// hosted viewer. The token and the instance id arrive on stdin, a line
/// each; the port goes to stdout once the server listens.
pub async fn serve(archive: PathBuf, port: u16) -> Result<i32, CuaError> {
    use tokio::io::AsyncReadExt as _;
    let mut secrets = String::new();
    tokio::io::stdin()
        .take(1024)
        .read_to_string(&mut secrets)
        .await
        .map_err(internal)?;
    let mut secrets = secrets.lines().map(|l| l.trim().to_string());
    let token = secrets.next().unwrap_or_default();
    let instance = secrets.next().unwrap_or_default();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(internal)?;
    let port = listener.local_addr().map_err(internal)?.port();
    writeln!(std::io::stdout(), "{port}").map_err(internal)?;
    serve_on(listener, archive, token, instance).await?;
    Ok(0)
}

async fn serve_on(
    listener: tokio::net::TcpListener,
    archive: PathBuf,
    token: String,
    instance: String,
) -> Result<(), CuaError> {
    if token.len() < MIN_TOKEN_LEN || instance.len() < MIN_TOKEN_LEN {
        return Err(CuaError::InvalidArgument(
            "`trajectory serve` is started by `trajectory view`, which passes it a token".into(),
        ));
    }
    let server = Arc::new(ArchiveServer {
        url_path: archive_url_path(&archive)?,
        archive,
        token,
        instance: HeaderValue::from_str(&instance).map_err(internal)?,
        port: listener.local_addr().map_err(internal)?.port(),
        stop: tokio::sync::watch::Sender::new(false),
    });
    let app = axum::Router::new()
        .route(SHUTDOWN_PATH, axum::routing::post(shutdown))
        .fallback(send_archive)
        .layer(axum::middleware::from_fn_with_state(server.clone(), guard))
        .with_state(server.clone());
    let serving = axum::serve(listener, app).with_graceful_shutdown(stopping(server.clone()));
    tokio::select! {
        served = serving.into_future() => served.map_err(internal),
        // A stalled client must not keep the process alive.
        () = async {
            stopping(server).await;
            tokio::time::sleep(DRAIN_TIMEOUT).await;
        } => Ok(()),
    }
}

/// Resolves once `server` was asked to shut down.
async fn stopping(server: Arc<ArchiveServer>) {
    // `server` holds the sender, so the channel cannot close here.
    let _ = server.stop.subscribe().wait_for(|stop| *stop).await;
}

/// `POST` [`SHUTDOWN_PATH`]: only for `cua trajectory stop`. [`guard`] has
/// checked the credentials given; this also refuses every web page, the
/// hosted viewer included, and a token that is only in the URL.
async fn shutdown(State(server): State<Arc<ArchiveServer>>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return Denied::Origin.into_response();
    }
    if !headers.contains_key(header::AUTHORIZATION) {
        return Denied::Token.into_response();
    }
    server.stop.send_replace(true);
    (
        StatusCode::NO_CONTENT,
        [(
            HeaderName::from_static(INSTANCE_HEADER),
            server.instance.clone(),
        )],
    )
        .into_response()
}

/// Why a request is refused.
#[derive(Debug, PartialEq, Eq)]
enum Denied {
    Host,
    Origin,
    Token,
}

impl IntoResponse for Denied {
    fn into_response(self) -> Response {
        match self {
            Denied::Host => (StatusCode::FORBIDDEN, "unexpected Host header").into_response(),
            Denied::Origin => (StatusCode::FORBIDDEN, "origin not allowed").into_response(),
            Denied::Token => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "missing or wrong token: open the URL `cua trajectory view` printed",
            )
                .into_response(),
        }
    }
}

/// The value of a header that must not repeat: `Err` when it does.
fn single<'a>(headers: &'a HeaderMap, name: &header::HeaderName) -> Result<Option<&'a [u8]>, ()> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (_, Some(_)) => Err(()),
        (value, None) => Ok(value.map(HeaderValue::as_bytes)),
    }
}

impl ArchiveServer {
    /// Exactly one `Host`, naming this listener. A DNS-rebound page sends
    /// its own host name instead.
    fn check_host(&self, headers: &HeaderMap) -> Result<(), Denied> {
        let host = single(headers, &header::HOST)
            .ok()
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .ok_or(Denied::Host)?;
        // Clients leave out the default port.
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port == self.port.to_string() => name,
            None if self.port == 80 => host,
            _ => return Err(Denied::Host),
        };
        if name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost") {
            Ok(())
        } else {
            Err(Denied::Host)
        }
    }

    /// Whether the request comes from the hosted viewer (`true`) or carries
    /// no `Origin` (`false`: a navigation or a local client).
    fn check_origin(&self, headers: &HeaderMap) -> Result<bool, Denied> {
        match single(headers, &header::ORIGIN) {
            Ok(None) => Ok(false),
            Ok(Some(o)) if o == VIEWER_ORIGIN.as_bytes() => Ok(true),
            _ => Err(Denied::Origin),
        }
    }

    /// One token, as `Authorization: Bearer` or, without that header, as the
    /// `token` query parameter (the viewer fetches a plain URL).
    fn check_token(&self, headers: &HeaderMap, uri: &Uri) -> Result<(), Denied> {
        use subtle::ConstantTimeEq as _;
        let given = match single(headers, &header::AUTHORIZATION).map_err(|()| Denied::Token)? {
            Some(value) => value
                .split_at_checked(7)
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(b"Bearer "))
                .map(|(_, token)| token.to_vec()),
            None => {
                let mut tokens = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                    .filter(|(k, _)| k == "token")
                    .map(|(_, v)| v.into_owned().into_bytes());
                tokens.next().filter(|_| tokens.next().is_none())
            }
        }
        .ok_or(Denied::Token)?;
        if bool::from(given.as_slice().ct_eq(self.token.as_bytes())) {
            Ok(())
        } else {
            Err(Denied::Token)
        }
    }
}

/// Checks every request before [`send_archive`] or [`shutdown`] and sets the headers every
/// response carries, refusals included.
async fn guard(State(server): State<Arc<ArchiveServer>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let origin = server
        .check_host(headers)
        .and_then(|()| server.check_origin(headers));
    let from_viewer = origin == Ok(true);
    let preflight = from_viewer
        && request.method() == Method::OPTIONS
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let private_network = preflight
        && single(
            headers,
            &HeaderName::from_static("access-control-request-private-network"),
        ) == Ok(Some(b"true"));
    let allowed = match origin {
        // Browsers send a preflight without credentials; it reveals nothing.
        Ok(_) if preflight => Ok(()),
        Ok(_) => server.check_token(headers, request.uri()),
        Err(denied) => Err(denied),
    };
    let mut response = match allowed {
        Ok(()) if preflight => (
            StatusCode::NO_CONTENT,
            [
                (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD"),
                (header::ACCESS_CONTROL_ALLOW_HEADERS, "Authorization"),
            ],
        )
            .into_response(),
        Ok(()) => next.run(request).await,
        Err(denied) => denied.into_response(),
    };
    let h = response.headers_mut();
    for (name, value) in [
        (header::VARY, "Origin"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    // Other sites cannot embed the archive either (CORS does not cover that).
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    if from_viewer {
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static(VIEWER_ORIGIN),
        );
    }
    if private_network {
        h.insert(
            "access-control-allow-private-network",
            HeaderValue::from_static("true"),
        );
    }
    response
}

/// `GET`/`HEAD` of the archive. The request path is only ever compared with
/// the archive's own, never turned into a file path.
async fn send_archive(State(server): State<Arc<ArchiveServer>>, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    if request.uri().path() != server.url_path {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    match read_regular(&server.archive).await {
        Ok(data) => (
            [(header::CONTENT_TYPE, "application/zip")],
            Body::from(data),
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Reads `path` unless it is a symlink or another special file.
async fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        // Uses `O_NOFOLLOW | O_NONBLOCK` on Unix (refusing symlinks and
        // avoiding FIFO blocking) and opens reparse points unfollowed on
        // Windows, so the type check runs on the opened handle with no TOCTOU
        // gap.
        let mut file = cua_home::open_no_follow(&path, std::fs::OpenOptions::new().read(true))?;
        if !file.metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(data)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// `cua trajectory clean`.
pub fn cmd_clean(
    older_than: Option<i64>,
    machine: Option<String>,
    yes: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    if let Some(m) = machine.as_deref() {
        validate_machine(m)?;
    }
    // Before anything is listed: a negative age would match every session, the
    // newest ones too.
    if older_than.is_some_and(|days| days < 0) {
        return Err(CuaError::InvalidArgument(
            "--older-than must be 0 or more days".into(),
        ));
    }
    let mut sessions = list(machine.as_deref());
    if sessions.is_empty() {
        line(out, "No trajectory sessions to clean.");
        return Ok(0);
    }
    if let Some(days) = older_than {
        // Nothing is older than an age the calendar cannot hold.
        let cutoff = chrono::Duration::try_days(days)
            .and_then(|age| chrono::Local::now().naive_local().checked_sub_signed(age));
        sessions.retain(|s| cutoff.is_some_and(|c| created_of(Path::new(&s.path)) < c));
    }
    if sessions.is_empty() {
        line(out, "No sessions match the criteria.");
        return Ok(0);
    }
    if !yes {
        crate::errln!("Will delete {} session(s):", sessions.len());
        for s in &sessions {
            crate::errln!("  {}/{} ({} turns)", s.machine, s.session, s.turns);
        }
        if !util::confirm("Continue?", false) {
            line(out, "Cancelled.");
            return Ok(1);
        }
    }
    let (mut n, mut failed) = (0, 0);
    for s in &sessions {
        let p = PathBuf::from(&s.path);
        match std::fs::remove_dir_all(&p) {
            Ok(()) => n += 1,
            Err(e) => {
                crate::errln!("Could not delete {}/{}: {e}", s.machine, s.session);
                failed += 1;
            }
        }
        let _ = std::fs::remove_file(p.with_file_name(format!("{}.zip", s.session)));
        if let Some(m) = p.parent()
            && std::fs::read_dir(m)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(m);
        }
    }
    line(out, format!("Deleted {n} session(s)."));
    Ok(i32::from(failed > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trips_through_the_system_unzip() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("20260101-000000");
        std::fs::create_dir_all(s.join("turn_001")).unwrap();
        std::fs::write(s.join("turn_001/a.json"), b"{\"a\":1}").unwrap();
        std::fs::write(s.join("turn_001/screenshot.png"), vec![7u8; 5000]).unwrap();
        let z = zip_session(&s).unwrap();
        let bytes = std::fs::read(&z).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        // Cross-check with the platform unzip when present (read-only listing).
        if let Ok(o) = std::process::Command::new("unzip")
            .arg("-t")
            .arg(&z)
            .output()
        {
            let t = String::from_utf8_lossy(&o.stdout);
            assert!(t.contains("No errors detected"), "{t}");
        }
    }

    /// Commands of one session that run at once each keep their own turn.
    #[test]
    fn turns_recorded_at_once_do_not_overwrite_each_other() {
        let d = tempfile::tempdir().unwrap();
        let session = d.path().join("20260101-000000");
        const EACH: usize = 20;
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for t in 0..8 {
                let (session, start) = (&session, &start);
                s.spawn(move || {
                    start.wait();
                    for i in 0..EACH {
                        let shot = format!("{t}-{i}");
                        let dir = record_turn(
                            session,
                            "click",
                            serde_json::json!({}),
                            Some(shot.as_bytes()),
                        )
                        .unwrap();
                        let kept = std::fs::read_to_string(dir.join("screenshot.png")).unwrap();
                        assert_eq!(kept, shot);
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&session).unwrap().count(), 8 * EACH);
    }

    #[test]
    fn an_impossible_age_deletes_nothing() {
        let _env = util::test_env::isolated();
        let s = new_session("box").unwrap();
        record_turn(&s, "click", serde_json::json!({}), None).unwrap();
        for machine in [None, Some("empty".to_string())] {
            for days in [-1, i64::MIN] {
                let e = cmd_clean(Some(days), machine.clone(), true, &mut Vec::new()).unwrap_err();
                assert!(matches!(e, CuaError::InvalidArgument(_)), "{days}: {e}");
                assert!(s.is_dir(), "{days}");
            }
        }
        // Nothing is that old; a session of today is not a day old either.
        for days in [i64::MAX, 1_000_000_000, 1] {
            let code = cmd_clean(Some(days), None, true, &mut Vec::new()).unwrap();
            assert_eq!(code, 0, "{days}");
            assert!(s.is_dir(), "{days}");
        }
    }

    /// The screen and what was typed on it are nobody else's to read.
    #[cfg(unix)]
    #[test]
    fn a_recorded_turn_is_the_owners_only() {
        use std::os::unix::fs::PermissionsExt;
        let _env = util::test_env::isolated();
        let session = new_session("box").unwrap();
        let typed = serde_json::json!({"text": "hunter2"});
        let turn = record_turn(&session, "type", typed, Some(b"png")).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for dir in [&root(), &root().join("box"), &session, &turn] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        let files: Vec<_> = std::fs::read_dir(&turn).unwrap().flatten().collect();
        assert_eq!(files.len(), 2);
        for f in files {
            assert_eq!(mode(&f.path()), 0o600, "{}", f.path().display());
        }
    }

    #[test]
    fn sanitize_machine_names() {
        assert_eq!(sanitize("a/b"), "a_b");
        assert_eq!(sanitize(".."), "unknown");
    }

    #[cfg(unix)]
    #[test]
    fn zip_and_listing_skip_symlinks() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        let s = d.path().join("box/20260101-000000");
        std::fs::create_dir_all(s.join("turn_001")).unwrap();
        std::fs::write(s.join("turn_001/a.json"), "{}").unwrap();
        symlink(outside.join("secret.txt"), s.join("turn_001/link.json")).unwrap();
        symlink(&outside, s.join("turn_002")).unwrap();
        // A symlink where the archive goes is replaced, not written through.
        let victim = outside.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        symlink(&victim, d.path().join("box/20260101-000000.zip")).unwrap();

        let mut files = vec![];
        collect_files(&s, &s, &mut files).unwrap();
        assert_eq!(files, [PathBuf::from("turn_001/a.json")]);
        assert_eq!(sorted_dirs(&s), [s.join("turn_001")]);
        let zip = zip_session(&s).unwrap();
        assert!(std::fs::symlink_metadata(&zip).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn zip_session_refuses_symlink_root() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        std::fs::create_dir_all(target.join("turn_001")).unwrap();
        std::fs::write(target.join("turn_001/a.json"), "{}").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = zip_session(&link).unwrap_err();
        assert!(matches!(err, CuaError::InvalidArgument(_)), "{err:?}");
        assert!(!d.path().join("link.zip").exists());
    }

    #[cfg(unix)]
    #[test]
    fn list_and_clean_skip_symlinked_machine_dir() {
        let _env = util::test_env::isolated();
        let outside = tempfile::tempdir().unwrap();
        let target_session = outside.path().join("20260101-000000/turn_001");
        std::fs::create_dir_all(&target_session).unwrap();
        let keep = target_session.join("a.json");
        std::fs::write(&keep, "{}").unwrap();
        let target_zip = outside.path().join("20260101-000000.zip");
        std::fs::write(&target_zip, "PK").unwrap();

        let traj = root();
        std::fs::create_dir_all(traj.join("box/20260101-000000/turn_001")).unwrap();
        std::os::unix::fs::symlink(outside.path(), traj.join("link")).unwrap();

        assert!(list(Some("link")).is_empty());
        assert_eq!(list(Some("box")).len(), 1);
        let mut out = Vec::new();
        assert_eq!(
            cmd_clean(None, Some("link".into()), true, &mut out).unwrap(),
            0
        );
        assert!(keep.exists());
        assert!(target_zip.exists());
    }

    #[test]
    fn traversal_machine_names_are_rejected_without_touching_unknown() {
        let _env = util::test_env::isolated();
        let keep = root().join("unknown/20260101-000000/turn_001/a.json");
        std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
        std::fs::write(&keep, "{}").unwrap();
        let keep_alias = root().join("C_x/20260101-000000/turn_001/a.json");
        std::fs::create_dir_all(keep_alias.parent().unwrap()).unwrap();
        std::fs::write(&keep_alias, "{}").unwrap();

        for bad in [
            "", "..", ".", "../x", "..\\x", "C:\\x", "C:x", "a/b", "a\0b",
        ] {
            assert!(
                matches!(validate_machine(bad), Err(CuaError::InvalidArgument(_))),
                "{bad:?}"
            );
            assert!(list(Some(bad)).is_empty(), "{bad:?}");
            let mut out = Vec::new();
            assert!(
                matches!(
                    cmd_ls(Some(bad.into()), false, &mut out),
                    Err(CuaError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
            assert!(
                matches!(
                    cmd_ls(Some(bad.into()), true, &mut out),
                    Err(CuaError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
            assert!(
                matches!(
                    cmd_clean(None, Some(bad.into()), true, &mut out),
                    Err(CuaError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
            assert!(out.is_empty(), "{bad:?}");
        }

        assert!(keep.exists());
        assert!(keep_alias.exists());
        assert_eq!(validate_machine("unknown").unwrap(), "unknown");
        assert_eq!(list(Some("unknown")).len(), 1);
        assert_eq!(validate_machine("my box").unwrap(), "my_box");
    }

    const TOKEN: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";
    const INSTANCE: &str = "GFEDCBAzyxwvutsrqponmlkjihgfedcba9876543210";
    const ZIP: &str = "/20260101-000000.zip";

    /// A server over one archive, with files beside it that must stay private.
    struct Served {
        // Keeps the TempDir alive on non-Unix; Unix tests inspect `.dir`.
        #[cfg_attr(not(unix), allow(dead_code))]
        dir: tempfile::TempDir,
        port: u16,
        task: tokio::task::JoinHandle<Result<(), CuaError>>,
    }

    impl Drop for Served {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct Reply {
        status: u16,
        /// Lowercase status line and headers.
        head: String,
        body: String,
    }

    impl Served {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("20260101-000000.zip");
            std::fs::write(&archive, "PK-archive").unwrap();
            std::fs::write(dir.path().join("other.zip"), "PK-other").unwrap();
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let task = tokio::spawn(serve_on(l, archive, TOKEN.into(), INSTANCE.into()));
            Self { dir, port, task }
        }

        /// Sends the request byte for byte (`PORT` is replaced), so
        /// duplicate headers and dot segments reach the server.
        async fn raw(&self, request_line: &str, headers: &[&str]) -> Reply {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let mut req = format!("{request_line} HTTP/1.1\r\n");
            for h in headers {
                req += &format!("{}\r\n", h.replace("PORT", &self.port.to_string()));
            }
            req += "Connection: close\r\n\r\n";
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
                .await
                .unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).await.unwrap();
            let (head, body) = raw.split_once("\r\n\r\n").expect("a response");
            Reply {
                status: head.split(' ').nth(1).unwrap().parse().unwrap(),
                head: head.to_ascii_lowercase(),
                body: body.into(),
            }
        }

        async fn get(&self, headers: &[&str]) -> Reply {
            self.raw(&format!("GET {ZIP}?token={TOKEN}"), headers).await
        }
    }

    const HOST: &str = "Host: 127.0.0.1:PORT";
    const VIEWER: &str = "Origin: https://cua.ai";

    fn assert_refused(r: &Reply, status: u16) {
        assert_eq!(r.status, status, "{}", r.head);
        assert!(!r.body.contains("PK-"), "{}", r.body);
        assert_private(r);
        if status == 403 {
            assert!(!r.head.contains("access-control-"), "{}", r.head);
        }
    }

    fn assert_private(r: &Reply) {
        for h in [
            "vary: origin",
            "cache-control: no-store",
            "referrer-policy: no-referrer",
            "x-content-type-options: nosniff",
            "cross-origin-resource-policy: same-origin",
        ] {
            assert!(r.head.contains(h), "{h} missing: {}", r.head);
        }
        assert!(!r.head.contains("allow-credentials"), "{}", r.head);
        assert!(!r.head.contains("allow-origin: *"), "{}", r.head);
    }

    #[tokio::test]
    async fn the_hosted_viewer_reads_the_archive() {
        let s = Served::new().await;
        let r = s.get(&[HOST, VIEWER]).await;
        assert_eq!((r.status, r.body.as_str()), (200, "PK-archive"));
        assert!(
            r.head
                .contains("access-control-allow-origin: https://cua.ai\r\n")
        );
        assert!(r.head.contains("content-type: application/zip"));
        assert_private(&r);

        // A local client: no Origin, so no CORS headers.
        let bearer = format!("Authorization: Bearer {TOKEN}");
        let r = s
            .raw(&format!("GET {ZIP}"), &["Host: localhost:PORT", &bearer])
            .await;
        assert_eq!((r.status, r.body.as_str()), (200, "PK-archive"));
        assert!(!r.head.contains("access-control-"), "{}", r.head);
        assert_private(&r);

        let r = s
            .raw(&format!("HEAD {ZIP}?token={TOKEN}"), &[HOST, VIEWER])
            .await;
        assert_eq!((r.status, r.body.as_str()), (200, ""));
        assert!(r.head.contains("content-length: 10"), "{}", r.head);
    }

    #[tokio::test]
    async fn an_unexpected_host_is_refused() {
        let s = Served::new().await;
        for hosts in [
            &[][..],
            &["Host: evil.example:PORT"],
            &["Host: 127.0.0.1.evil.example:PORT"],
            &["Host: 127.0.0.1"],
            &["Host: localhost"],
            &["Host: 127.0.0.1:1"],
            &["Host: 0.0.0.0:PORT"],
            &["Host: [::1]:PORT"],
            &["Host: user@127.0.0.1:PORT"],
            &["Host:"],
            &[HOST, HOST],
            &[HOST, "Host: evil.example:PORT"],
        ] {
            assert_refused(&s.get(hosts).await, 403);
            let viewer = [hosts, &[VIEWER]].concat();
            assert_refused(&s.get(&viewer).await, 403);
        }
    }

    #[tokio::test]
    async fn another_origin_is_refused_even_with_the_token() {
        let s = Served::new().await;
        for origins in [
            &["Origin: https://evil.example"][..],
            &["Origin: http://cua.ai"],
            &["Origin: https://cua.ai.evil.example"],
            &["Origin: https://www.cua.ai"],
            &["Origin: https://cua.ai:8443"],
            &["Origin: https://CUA.ai"],
            &["Origin: null"],
            &["Origin:"],
            &["Origin: http://127.0.0.1:PORT"],
            &[VIEWER, VIEWER],
            &[VIEWER, "Origin: https://evil.example"],
            &["Origin: https://evil.example", VIEWER],
        ] {
            let headers = [&[HOST], origins].concat();
            assert_refused(&s.get(&headers).await, 403);
            let preflight = [&headers[..], &["Access-Control-Request-Method: GET"]].concat();
            assert_refused(&s.raw(&format!("OPTIONS {ZIP}"), &preflight).await, 403);
        }
    }

    #[tokio::test]
    async fn every_path_and_method_needs_the_token() {
        let s = Served::new().await;
        let wrong = TOKEN.replace('G', "H");
        for target in [
            ZIP.to_string(),
            "/".into(),
            "/missing".into(),
            format!("{ZIP}?token="),
            format!("{ZIP}?token={wrong}"),
            format!("{ZIP}?token={}", &TOKEN[1..]),
            format!("{ZIP}?token={TOKEN}x"),
            format!("{ZIP}?token={TOKEN}&token={TOKEN}"),
            format!("{ZIP}?token={wrong}&token={TOKEN}"),
        ] {
            for method in ["GET", "HEAD", "POST", "OPTIONS"] {
                let r = s.raw(&format!("{method} {target}"), &[HOST]).await;
                assert_refused(&r, 401);
            }
        }
        let good = format!("Authorization: Bearer {TOKEN}");
        for auth in [
            &["Authorization: Bearer"][..],
            &["Authorization: Bearer nope"],
            &["Authorization: Basic nope"],
            &[good.as_str(), good.as_str()],
        ] {
            // A bad header is not rescued by a good query token.
            let headers = [&[HOST], auth].concat();
            assert_refused(&s.get(&headers).await, 401);
        }
    }

    #[tokio::test]
    async fn only_the_viewer_gets_a_preflight_answer() {
        let s = Served::new().await;
        let r = s
            .raw(
                &format!("OPTIONS {ZIP}"),
                &[
                    HOST,
                    VIEWER,
                    "Access-Control-Request-Method: GET",
                    "Access-Control-Request-Private-Network: true",
                ],
            )
            .await;
        assert_eq!(r.status, 204);
        for h in [
            "access-control-allow-origin: https://cua.ai",
            "access-control-allow-methods: get, head",
            "access-control-allow-headers: authorization",
            "access-control-allow-private-network: true",
        ] {
            assert!(r.head.contains(h), "{h} missing: {}", r.head);
        }
        assert_private(&r);
        for pna in [
            &["Access-Control-Request-Private-Network: false"][..],
            &["Access-Control-Request-Private-Network: TRUE"],
            &[
                "Access-Control-Request-Private-Network: true",
                "Access-Control-Request-Private-Network: true",
            ],
        ] {
            let headers = [&[HOST, VIEWER, "Access-Control-Request-Method: GET"], pna].concat();
            let r = s.raw(&format!("OPTIONS {ZIP}"), &headers).await;
            assert_eq!(r.status, 204, "{pna:?}: {}", r.head);
            assert!(
                !r.head.contains("access-control-allow-private-network"),
                "{pna:?}: {}",
                r.head
            );
        }
        let r = s
            .raw(&format!("POST {ZIP}?token={TOKEN}"), &[HOST, VIEWER])
            .await;
        assert_refused(&r, 405);
    }

    #[tokio::test]
    async fn nothing_but_the_archive_is_served() {
        let s = Served::new().await;
        for path in [
            "/",
            "/other.zip",
            "/../other.zip",
            "/./20260101-000000.zip",
            "//20260101-000000.zip",
            "/%2e%2e/other.zip",
            "/..%2fother.zip",
            "/20260101-000000.zip/../other.zip",
            "/../../../../../../etc/passwd",
            "//etc/passwd",
            "/%2fetc%2fpasswd",
            "/20260101-000000.zip%00",
        ] {
            let r = s.raw(&format!("GET {path}?token={TOKEN}"), &[HOST]).await;
            assert_refused(&r, 404);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_in_place_of_the_archive_is_not_followed() {
        let s = Served::new().await;
        let archive = s.dir.path().join("20260101-000000.zip");
        std::fs::remove_file(&archive).unwrap();
        assert_refused(&s.get(&[HOST]).await, 404);
        std::os::unix::fs::symlink(s.dir.path().join("other.zip"), &archive).unwrap();
        assert_refused(&s.get(&[HOST]).await, 404);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_in_place_of_the_archive_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;
        let s = Served::new().await;
        let archive = s.dir.path().join("20260101-000000.zip");
        std::fs::remove_file(&archive).unwrap();
        let cpath = std::ffi::CString::new(archive.as_os_str().as_bytes()).unwrap();
        // SAFETY: `cpath` is a valid NUL-terminated path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let r = tokio::time::timeout(std::time::Duration::from_secs(2), s.get(&[HOST]))
            .await
            .expect("fifo must not block");
        assert_refused(&r, 404);
    }

    #[tokio::test]
    async fn serving_needs_a_real_token() {
        for (token, instance) in [("", INSTANCE), ("short", INSTANCE), (TOKEN, "")] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let r = serve_on(l, "a.zip".into(), token.into(), instance.into()).await;
            assert!(matches!(r, Err(CuaError::InvalidArgument(_))), "{r:?}");
        }
        let token = random_token();
        assert!(token.len() >= MIN_TOKEN_LEN);
        assert_ne!(token, random_token());
    }

    /// Records a server at `port` as `view` does, with this test's own pid:
    /// a `stop` that signalled the recorded pid would end the test run.
    fn record(port: u16, token: &str, instance: &str) {
        let state = ServerState {
            pid: std::process::id(),
            port,
            token: token.into(),
            instance: instance.into(),
        };
        util::write_private(&state_file(), &serde_json::to_vec(&state).unwrap()).unwrap();
    }

    /// A reserved port that nothing listens on and the system never hands
    /// out, so no test running beside this one can take it.
    const CLOSED_PORT: u16 = 1;

    /// Another program on a loopback port: answers every connection with
    /// `reply` and closes it, or never answers.
    async fn other_service(reply: Option<&'static str>) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut open = vec![];
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                match reply {
                    Some(reply) => {
                        let _ = s.read(&mut [0u8; 4096]).await;
                        let _ = s.write_all(reply.as_bytes()).await;
                    }
                    None => open.push(s),
                }
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn shutdown_needs_the_bearer_token_and_no_origin() {
        let s = Served::new().await;
        let good = format!("Authorization: Bearer {TOKEN}");
        let wrong = format!("Authorization: Bearer {}", TOKEN.replace('G', "H"));
        let post = format!("POST {SHUTDOWN_PATH}");
        let in_url = format!("{post}?token={TOKEN}");
        for (line, headers, status) in [
            (&post, &[HOST][..], 401),
            (&post, &[HOST, &wrong], 401),
            (&post, &[HOST, &good, &good], 401),
            // The token of the viewer's URL alone is not enough.
            (&in_url, &[HOST], 401),
            // Not even the hosted viewer may stop the server.
            (&post, &[HOST, VIEWER, &good], 403),
            (&in_url, &[HOST, VIEWER], 403),
            (&post, &[HOST, "Origin: https://evil.example", &good], 403),
            (&post, &[HOST, "Origin: http://127.0.0.1:PORT", &good], 403),
            (&post, &[HOST, "Origin: null", &good], 403),
            (&post, &["Host: evil.example:PORT", &good], 403),
        ] {
            let r = s.raw(line, headers).await;
            assert_eq!(r.status, status, "{line} {headers:?}: {}", r.head);
            assert!(!r.head.contains(INSTANCE_HEADER), "{}", r.head);
            assert_private(&r);
        }
        let r = s.raw(&format!("GET {SHUTDOWN_PATH}"), &[HOST, &good]).await;
        assert_eq!(r.status, 405);
        // Still serving after all of that.
        assert_eq!(s.get(&[HOST]).await.status, 200);
        assert!(!s.task.is_finished());
    }

    #[tokio::test]
    async fn an_authenticated_shutdown_ends_the_server() {
        let mut s = Served::new().await;
        // A client that never finishes its request does not hold it up.
        let mut stalled = tokio::net::TcpStream::connect(("127.0.0.1", s.port))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stalled, b"GET / HTTP/1.1\r\nHost:")
            .await
            .unwrap();
        let good = format!("Authorization: Bearer {TOKEN}");
        let r = s
            .raw(&format!("POST {SHUTDOWN_PATH}"), &[HOST, &good])
            .await;
        assert_eq!(r.status, 204);
        let named = format!("{INSTANCE_HEADER}: {}", INSTANCE.to_ascii_lowercase());
        assert!(r.head.contains(&named), "{}", r.head);
        assert_private(&r);
        tokio::time::timeout(DRAIN_TIMEOUT * 5, &mut s.task)
            .await
            .expect("the server ends")
            .unwrap()
            .unwrap();
        assert_eq!(is_listening(s.port).await, Ok(false));
    }

    #[test]
    fn clean_keeps_every_session_when_the_age_makes_no_sense() {
        let _env = util::test_env::isolated();
        let session = root().join("box/20260101-000000");
        std::fs::create_dir_all(&session).unwrap();
        let mut out = Vec::new();
        assert!(cmd_clean(Some(-1), None, true, &mut out).is_err());
        assert_eq!(cmd_clean(Some(i64::MAX), None, true, &mut out).unwrap(), 0);
        // More days than the calendar has, though not than a duration.
        assert_eq!(
            cmd_clean(Some(1_000_000_000), None, true, &mut out).unwrap(),
            0
        );
        assert!(session.exists());
        assert_eq!(cmd_clean(Some(0), None, true, &mut out).unwrap(), 0);
        assert!(!session.exists());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // The guard isolates this test's CUA_HOME.
    async fn stop_ends_the_recorded_server_only() {
        let _env = util::test_env::isolated();
        assert_eq!(stop_server().await.unwrap(), Stop::NoServer);

        let s = Served::new().await;
        // Another server has the port of a dead one: it is left alone.
        for (token, instance) in [(random_token(), INSTANCE), (random_token(), TOKEN)] {
            record(s.port, &token, instance);
            assert_eq!(stop_server().await.unwrap(), Stop::Stale);
            assert!(!state_file().exists());
            assert_eq!(s.get(&[HOST]).await.status, 200);
        }

        record(s.port, TOKEN, INSTANCE);
        let pid = std::process::id();
        assert_eq!(stop_server().await.unwrap(), Stop::Stopped(pid));
        assert!(!state_file().exists());
        assert_eq!(is_listening(s.port).await, Ok(false));
        assert_eq!(stop_server().await.unwrap(), Stop::NoServer);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // The guard isolates this test's CUA_HOME.
    async fn stop_cleans_up_after_a_dead_server_and_kills_nothing() {
        let _env = util::test_env::isolated();
        // The recorded pid is alive (this test), as if it had been reused.
        record(CLOSED_PORT, TOKEN, INSTANCE);
        assert_eq!(stop_server().await.unwrap(), Stop::Stale);
        assert!(!state_file().exists());

        // A file from an older version, and a damaged one.
        let old = serde_json::json!({"pid": std::process::id(), "port": CLOSED_PORT});
        for raw in [old.to_string(), "{".into(), String::new()] {
            util::write_private(&state_file(), raw.as_bytes()).unwrap();
            assert_eq!(stop_server().await.unwrap(), Stop::Stale, "{raw}");
            assert!(!state_file().exists());
        }

        // Another program that speaks HTTP took the port.
        let (port, other) =
            other_service(Some("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")).await;
        record(port, TOKEN, INSTANCE);
        assert_eq!(stop_server().await.unwrap(), Stop::Stale);
        assert!(!state_file().exists());
        assert!(!other.is_finished());
        other.abort();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // The guard isolates this test's CUA_HOME.
    async fn stop_fails_closed_when_the_listener_is_unknown() {
        let _env = util::test_env::isolated();
        for (reply, token, why) in [
            (None, TOKEN, "no answer"),
            (Some("not http\r\n"), TOKEN, "no answer"),
            // An older version's file has no token.
            (None, "", "an older cua started it"),
        ] {
            let (port, other) = other_service(reply).await;
            record(port, token, INSTANCE);
            let e = stop_server().await.unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
            assert!(e.contains("No process was killed"), "{e}");
            assert!(!e.contains(INSTANCE), "{e}");
            assert!(state_file().exists());
            assert!(!other.is_finished());
            other.abort();
        }
    }

    /// Runs `probe` against the port of a listener that closes while the
    /// connection of the probe waits to be accepted.
    #[cfg(unix)]
    async fn close_during<F: std::future::Future>(probe: impl FnOnce(u16) -> F) -> F::Output {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut probe = std::pin::pin!(probe(listener.local_addr().unwrap().port()));
        std::future::poll_fn(|cx| {
            assert!(probe.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // Closed any earlier, the port would rightly refuse the connection.
        let listener = tokio::io::unix::AsyncFd::new(listener).unwrap();
        let _ = listener.readable().await.unwrap();
        drop(listener);
        probe.await
    }

    /// The system resets a connection the listener had not accepted when it
    /// closed. That is no failure, and no proof that the port is closed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_listener_that_closes_during_the_check_is_asked_again() {
        for _ in 0..20 {
            assert_eq!(close_during(is_listening).await, Ok(true));
            assert_eq!(close_during(wait_until_closed).await, Ok(true));
        }
    }

    #[test]
    fn zip_rejects_entries_that_overflow_the_format() {
        let mut w = ZipWriter {
            count: u16::MAX,
            ..Default::default()
        };
        let err = w.add("overflow.txt", b"x");
        assert!(err.is_err(), "adding a 65536th entry must fail, not panic");

        let mut w = ZipWriter::default();
        let long_name = "x".repeat(u16::MAX as usize + 1);
        let err = w.add(&long_name, b"x");
        assert!(err.is_err(), "a name longer than 65535 bytes must fail");

        let mut w = ZipWriter::default();
        let ok = w.add("ok.txt", b"hello");
        assert!(ok.is_ok());
    }

    #[test]
    fn archive_names_are_percent_encoded() {
        let p = archive_url_path(Path::new("/x/my run #1?.zip")).unwrap();
        assert_eq!(p, "/my%20run%20%231%3F.zip");
    }
}
