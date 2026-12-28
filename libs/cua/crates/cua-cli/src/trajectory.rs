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

fn pid_file() -> PathBuf {
    util::cua_home().join("trajectory_server.pid")
}

/// A new session directory for `machine`.
pub fn new_session(machine: &str) -> Result<PathBuf, CuaError> {
    let dir = root()
        .join(sanitize(machine))
        .join(util::timestamp("%Y%m%d-%H%M%S"));
    std::fs::create_dir_all(&dir).map_err(internal)?;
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

/// Records one turn.
pub fn record_turn(
    session: &Path,
    action_type: &str,
    params: serde_json::Value,
    screenshot: Option<&[u8]>,
) -> Result<PathBuf, CuaError> {
    let n = next_turn(session);
    let name = format!("turn_{n:03}");
    let dir = session.join(&name);
    std::fs::create_dir_all(&dir).map_err(internal)?;
    if let Some(png) = screenshot {
        std::fs::write(dir.join("screenshot.png"), png).map_err(internal)?;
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
    std::fs::write(
        dir.join(format!("{name}_agent_response.json")),
        serde_json::to_vec_pretty(&v)?,
    )
    .map_err(internal)?;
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
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).map_err(internal)?;
        let comp = enc.finish().map_err(internal)?;
        let crc = crc32fast::hash(data);
        let offset = self.buf.len() as u32;
        let (size, csize) = (data.len() as u32, comp.len() as u32);
        let n = name.as_bytes();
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
        local.extend((n.len() as u16).to_le_bytes());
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
        c.extend((n.len() as u16).to_le_bytes());
        c.extend([0u8; 8]); // extra, comment, disk, internal attrs
        c.extend(0u32.to_le_bytes()); // external attrs
        c.extend(offset.to_le_bytes());
        c.extend(n);
        self.count += 1;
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
pub fn cmd_view(target: Option<String>, port: u16, out: &mut dyn Write) -> Result<i32, CuaError> {
    let Some(session) = resolve(target.as_deref()) else {
        let label = target.map(|t| format!(" for '{t}'")).unwrap_or_default();
        return Err(CuaError::NotFound(format!(
            "no trajectory session found{label}"
        )));
    };
    let zip = zip_session(&session)?;
    stop_server(true);
    let token = random_token();
    let exe = std::env::current_exe().map_err(internal)?;
    let mut child = std::process::Command::new(exe)
        .args(["trajectory", "serve", "--port", &port.to_string()])
        .arg(&zip)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(internal)?;
    util::write_private(
        &pid_file(),
        serde_json::json!({"pid": child.id(), "port": port})
            .to_string()
            .as_bytes(),
    )?;
    // Over stdin: arguments are visible to every user of this computer.
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(token.as_bytes()).map_err(internal)?;
    }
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

/// Stops the file server started by `view`. Returns whether one ran.
pub fn stop_server(quiet: bool) -> bool {
    let p = pid_file();
    let Ok(raw) = std::fs::read_to_string(&p) else {
        if !quiet {
            eprintln!("No file server is running.");
        }
        return false;
    };
    let _ = std::fs::remove_file(&p);
    let Some(pid) = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| v["pid"].as_u64())
    else {
        return false;
    };
    let stopped = kill_own_server(pid as u32);
    if !quiet {
        if stopped {
            eprintln!("Stopped file server (pid {pid}).");
        } else {
            eprintln!("Server was not running (stale PID file removed).");
        }
    }
    stopped
}

/// Terminates `pid` only if it is our own `cua trajectory serve` process.
fn kill_own_server(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(o) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "args="])
            .output()
        else {
            return false;
        };
        let args = String::from_utf8_lossy(&o.stdout);
        if !(args.contains("trajectory") && args.contains("serve")) {
            return false;
        }
        // SAFETY: plain kill(2) on a pid we verified is our server.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 }
    }
    #[cfg(not(unix))]
    {
        cua_vmm::host::no_window(&mut std::process::Command::new("taskkill"))
            .args(["/PID", &pid.to_string(), "/F"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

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
    port: u16,
}

/// `cua trajectory serve ARCHIVE`: serves that one file on 127.0.0.1 to the
/// hosted viewer. The token arrives on stdin.
pub async fn serve(archive: PathBuf, port: u16) -> Result<i32, CuaError> {
    use tokio::io::AsyncReadExt as _;
    let mut token = String::new();
    tokio::io::stdin()
        .take(1024)
        .read_to_string(&mut token)
        .await
        .map_err(internal)?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(internal)?;
    serve_on(listener, archive, token.trim().to_string()).await?;
    Ok(0)
}

async fn serve_on(
    listener: tokio::net::TcpListener,
    archive: PathBuf,
    token: String,
) -> Result<(), CuaError> {
    if token.len() < MIN_TOKEN_LEN {
        return Err(CuaError::InvalidArgument(
            "`trajectory serve` is started by `trajectory view`, which passes it a token".into(),
        ));
    }
    let server = Arc::new(ArchiveServer {
        url_path: archive_url_path(&archive)?,
        archive,
        token,
        port: listener.local_addr().map_err(internal)?.port(),
    });
    let app = axum::Router::new()
        .fallback(send_archive)
        .layer(axum::middleware::from_fn_with_state(server.clone(), guard))
        .with_state(server);
    axum::serve(listener, app).await.map_err(internal)
}

/// Why a request may not read the archive.
#[derive(Debug, PartialEq, Eq)]
enum Denied {
    Host,
    Origin,
    Token,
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

/// Checks every request before [`send_archive`] and sets the headers every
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
        Err(Denied::Host) => (StatusCode::FORBIDDEN, "unexpected Host header").into_response(),
        Err(Denied::Origin) => (StatusCode::FORBIDDEN, "origin not allowed").into_response(),
        Err(Denied::Token) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or wrong token: open the URL `cua trajectory view` printed",
        )
            .into_response(),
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
    let mut sessions = list(machine.as_deref());
    if sessions.is_empty() {
        line(out, "No trajectory sessions to clean.");
        return Ok(0);
    }
    if let Some(days) = older_than {
        let cutoff = chrono::Local::now().naive_local() - chrono::Duration::days(days);
        sessions.retain(|s| created_of(Path::new(&s.path)) < cutoff);
    }
    if sessions.is_empty() {
        line(out, "No sessions match the criteria.");
        return Ok(0);
    }
    if !yes {
        eprintln!("Will delete {} session(s):", sessions.len());
        for s in &sessions {
            eprintln!("  {}/{} ({} turns)", s.machine, s.session, s.turns);
        }
        if !util::confirm("Continue?", false) {
            line(out, "Cancelled.");
            return Ok(1);
        }
    }
    let mut n = 0;
    for s in &sessions {
        let p = PathBuf::from(&s.path);
        if std::fs::remove_dir_all(&p).is_ok() {
            n += 1;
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
    Ok(0)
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
            let task = tokio::spawn(serve_on(l, archive, TOKEN.into()));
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
        for token in ["", "short"] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let r = serve_on(l, "a.zip".into(), token.into()).await;
            assert!(matches!(r, Err(CuaError::InvalidArgument(_))), "{r:?}");
        }
        let token = random_token();
        assert!(token.len() >= MIN_TOKEN_LEN);
        assert_ne!(token, random_token());
    }

    #[test]
    fn archive_names_are_percent_encoded() {
        let p = archive_url_path(Path::new("/x/my run #1?.zip")).unwrap();
        assert_eq!(p, "/my%20run%20%231%3F.zip");
    }
}
