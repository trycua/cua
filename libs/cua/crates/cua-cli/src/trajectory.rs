//! Trajectories: every `cua do` action is recorded into
//! `~/.cua/trajectories/<machine>/<YYYYMMDD-HHMMSS>/turn_NNN/` in the
//! TrajectoryViewer format (`turn_NNN_agent_response.json` plus an optional
//! `screenshot.png`). `cua trajectory` lists, exports, zips, serves and
//! cleans them.

use crate::util::{self, hint_line, internal, line};
use base64::Engine as _;
use cua_sdk::CuaError;
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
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

fn sorted_dirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    v.sort();
    v
}

/// Sessions, oldest first (optionally of one machine).
pub fn list(machine: Option<&str>) -> Vec<Session> {
    let machines = match machine {
        Some(m) => vec![root().join(m)],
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

/// Zips a session directory next to it (`<session>.zip`, deflate).
pub fn zip_session(session: &Path) -> Result<PathBuf, CuaError> {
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
    std::fs::write(&zip, w.finish()).map_err(internal)?;
    Ok(zip)
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CuaError> {
    for e in std::fs::read_dir(dir).map_err(internal)?.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(base, &p, out)?;
        } else if let Ok(rel) = p.strip_prefix(base) {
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

/// `cua trajectory view`: zips the session, serves its directory on
/// loopback (a detached `cua trajectory serve` process) and opens the
/// hosted viewer.
pub fn cmd_view(target: Option<String>, port: u16, out: &mut dyn Write) -> Result<i32, CuaError> {
    let Some(session) = resolve(target.as_deref()) else {
        let label = target.map(|t| format!(" for '{t}'")).unwrap_or_default();
        return Err(CuaError::NotFound(format!(
            "no trajectory session found{label}"
        )));
    };
    let zip = zip_session(&session)?;
    stop_server(true);
    let dir = zip.parent().unwrap_or(Path::new(".")).to_path_buf();
    let exe = std::env::current_exe().map_err(internal)?;
    let child = std::process::Command::new(exe)
        .args(["trajectory", "serve", "--port", &port.to_string()])
        .arg(&dir)
        .stdin(std::process::Stdio::null())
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
    let zip_name = zip
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let zip_url = format!("http://localhost:{port}/{zip_name}");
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

/// `cua trajectory serve DIR`: a CORS-enabled static file server on
/// 127.0.0.1 for the hosted viewer (GET, HEAD, OPTIONS; no directory
/// listings; paths never escape DIR).
pub async fn serve(dir: PathBuf, port: u16) -> Result<i32, CuaError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = dir.canonicalize().map_err(internal)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(internal)?;
    loop {
        let Ok((mut s, _)) = listener.accept().await else {
            continue;
        };
        let dir = dir.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            let mut n = 0;
            // Bounded header read.
            while n < buf.len() {
                match s.read(&mut buf[n..]).await {
                    Ok(0) | Err(_) => return,
                    Ok(k) => n += k,
                }
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let mut parts = req.split_whitespace();
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
            let cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\n";
            let resp = |status: &str, ctype: &str, len: usize| {
                format!(
                    "HTTP/1.1 {status}\r\n{cors}Content-Type: {ctype}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                )
            };
            if method == "OPTIONS" {
                let _ = s
                    .write_all(resp("204 No Content", "text/plain", 0).as_bytes())
                    .await;
                return;
            }
            let rel = path.split('?').next().unwrap_or("").trim_start_matches('/');
            let rel: String = url::form_urlencoded::parse(format!("p={rel}").as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            let file = dir
                .join(&rel)
                .canonicalize()
                .ok()
                .filter(|f| f.starts_with(&dir) && f.is_file());
            match (method, file) {
                ("GET" | "HEAD", Some(f)) => {
                    let data = tokio::fs::read(&f).await.unwrap_or_default();
                    let ctype = if rel.ends_with(".zip") {
                        "application/zip"
                    } else {
                        "application/octet-stream"
                    };
                    let _ = s
                        .write_all(resp("200 OK", ctype, data.len()).as_bytes())
                        .await;
                    if method == "GET" {
                        let _ = s.write_all(&data).await;
                    }
                }
                _ => {
                    let _ = s
                        .write_all(resp("404 Not Found", "text/plain", 9).as_bytes())
                        .await;
                    let _ = s.write_all(b"not found").await;
                }
            }
        });
    }
}

/// `cua trajectory clean`.
pub fn cmd_clean(
    older_than: Option<i64>,
    machine: Option<String>,
    yes: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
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

// ----------------------------------------------------------------- export

/// Output format for `cua trajectory export`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    /// Self-contained offline HTML viewer with embedded screenshots.
    Html,
    /// Structured JSON summary of the session and its turns.
    Json,
}

impl ExportFormat {
    /// File extension for this format.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Json => "json",
        }
    }

    /// Lowercase format name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Json => "json",
        }
    }
}

/// One recorded turn extracted from a trajectory session directory.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExportedTurn {
    /// Numeric turn index parsed from the `turn_NNN` directory name.
    pub turn: u32,
    /// Directory name (for example `turn_001`).
    pub name: String,
    /// Action type (`response.output[0].action.type`), or `"unknown"`.
    pub action_type: String,
    /// Full action object from `response.output[0].action`, or `null` if missing.
    pub action: serde_json::Value,
    /// Optional call identifier (`response.output[0].call_id`).
    pub call_id: Option<String>,
    /// Optional model name (`model` or `response.model`).
    pub model: Option<String>,
    /// Optional UNIX timestamp (`response.created_at`).
    pub created_at: Option<i64>,
    /// Whether `screenshot.png` was present for this turn.
    pub has_screenshot: bool,
    /// Size of `screenshot.png` in bytes (0 when absent).
    pub screenshot_bytes: usize,
    #[serde(skip)]
    screenshot_png: Option<Vec<u8>>,
}

/// Structured representation of a recorded trajectory session.
#[derive(Clone, Debug, serde::Serialize)]
pub struct TrajectoryExport {
    /// Target computer or sandbox name.
    pub machine: String,
    /// Session identifier (directory name).
    pub session: String,
    /// ISO-8601 creation timestamp.
    pub created: String,
    /// Number of recorded turns.
    pub turn_count: usize,
    /// Per-action counts, deterministically ordered by action type.
    pub action_counts: BTreeMap<String, usize>,
    /// Turns sorted in numeric turn order.
    pub turns: Vec<ExportedTurn>,
}

/// Loads a trajectory session directory into a deterministic [`TrajectoryExport`].
///
/// Subdirectories matching `turn_<u32>` are ordered numerically (so `turn_100`
/// comes after `turn_099`). Missing screenshots or missing/malformed response
/// JSON are tolerated per turn; a missing session directory returns
/// [`CuaError::NotFound`].
pub fn load_session(session: &Path) -> Result<TrajectoryExport, CuaError> {
    if !session.is_dir() {
        return Err(CuaError::NotFound(format!(
            "trajectory session directory not found: {}",
            session.display()
        )));
    }

    let session_name = session
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let machine = session
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let created = created_of(session).format("%Y-%m-%dT%H:%M:%S").to_string();

    let mut turn_dirs: Vec<(u32, String, PathBuf)> = std::fs::read_dir(session)
        .map_err(internal)?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_str()?.to_owned();
            let num = name.strip_prefix("turn_")?.parse::<u32>().ok()?;
            Some((num, name, path))
        })
        .collect();
    turn_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut action_counts = BTreeMap::new();
    let mut turns = Vec::with_capacity(turn_dirs.len());

    for (turn, name, dir) in turn_dirs {
        let resp_path = dir.join(format!("{name}_agent_response.json"));
        let parsed = std::fs::read(&resp_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());

        let output0 = parsed
            .as_ref()
            .and_then(|v| v.get("response"))
            .and_then(|r| r.get("output"))
            .and_then(|o| o.as_array())
            .and_then(|arr| arr.first());

        let action = output0
            .and_then(|o| o.get("action"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let action_type = action
            .get("type")
            .and_then(|t| t.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned();

        let call_id = output0
            .and_then(|o| o.get("call_id").or_else(|| o.get("id")))
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let model = parsed
            .as_ref()
            .and_then(|v| {
                v.get("model")
                    .or_else(|| v.get("response").and_then(|r| r.get("model")))
            })
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let created_at = parsed
            .as_ref()
            .and_then(|v| v.get("response"))
            .and_then(|r| r.get("created_at"))
            .and_then(|v| v.as_i64());

        let screenshot_png = std::fs::read(dir.join("screenshot.png"))
            .ok()
            .filter(|b| !b.is_empty());
        let has_screenshot = screenshot_png.is_some();
        let screenshot_bytes = screenshot_png.as_ref().map_or(0, Vec::len);

        *action_counts.entry(action_type.clone()).or_insert(0) += 1;

        turns.push(ExportedTurn {
            turn,
            name,
            action_type,
            action,
            call_id,
            model,
            created_at,
            has_screenshot,
            screenshot_bytes,
            screenshot_png,
        });
    }

    Ok(TrajectoryExport {
        machine,
        session: session_name,
        created,
        turn_count: turns.len(),
        action_counts,
        turns,
    })
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn safe_json_for_script(value: &impl serde::Serialize) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

#[derive(serde::Serialize)]
struct HtmlTurnPayload<'a> {
    turn: u32,
    name: &'a str,
    action_type: &'a str,
    action: &'a serde_json::Value,
    call_id: Option<&'a str>,
    model: Option<&'a str>,
    created_at: Option<i64>,
    has_screenshot: bool,
    screenshot_bytes: usize,
    screenshot_data_uri: Option<String>,
}

#[derive(serde::Serialize)]
struct HtmlSessionPayload<'a> {
    machine: &'a str,
    session: &'a str,
    created: &'a str,
    turn_count: usize,
    action_counts: &'a BTreeMap<String, usize>,
    turns: Vec<HtmlTurnPayload<'a>>,
}

/// Renders a self-contained offline HTML5 viewer for `export`.
///
/// The output makes zero external network requests, embeds all screenshots as
/// `data:image/png;base64,...` URIs, overlays coordinate markers for pointer
/// actions, and supports keyboard navigation (`ArrowLeft` / `ArrowRight`) and
/// action-type filtering.
pub fn render_html(export: &TrajectoryExport) -> String {
    let html_turns: Vec<HtmlTurnPayload<'_>> = export
        .turns
        .iter()
        .map(|t| {
            let screenshot_data_uri = t.screenshot_png.as_ref().map(|png| {
                let encoded = base64::engine::general_purpose::STANDARD.encode(png);
                format!("data:image/png;base64,{encoded}")
            });
            HtmlTurnPayload {
                turn: t.turn,
                name: &t.name,
                action_type: &t.action_type,
                action: &t.action,
                call_id: t.call_id.as_deref(),
                model: t.model.as_deref(),
                created_at: t.created_at,
                has_screenshot: t.has_screenshot,
                screenshot_bytes: t.screenshot_bytes,
                screenshot_data_uri,
            }
        })
        .collect();

    let payload = HtmlSessionPayload {
        machine: &export.machine,
        session: &export.session,
        created: &export.created,
        turn_count: export.turn_count,
        action_counts: &export.action_counts,
        turns: html_turns,
    };

    let embedded_json = safe_json_for_script(&payload);
    let machine_esc = escape_html(&export.machine);
    let session_esc = escape_html(&export.session);
    let created_esc = escape_html(&export.created);
    let title_esc = escape_html(&format!(
        "Cua Trajectory - {}/{}",
        export.machine, export.session
    ));

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_esc}</title>
<style>
:root {{
  --bg: #f6f8fa;
  --surface: #ffffff;
  --surface-alt: #f0f3f6;
  --border: #d0d7de;
  --text: #1f2328;
  --muted: #656d76;
  --accent: #0969da;
  --accent-soft: rgba(9, 105, 218, 0.12);
  --marker: #ef4444;
  --marker-ring: rgba(239, 68, 68, 0.28);
  --code-bg: #f6f8fa;
  --shadow: 0 1px 3px rgba(31, 35, 40, 0.08);
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: #0d1117;
    --surface: #161b22;
    --surface-alt: #21262d;
    --border: #30363d;
    --text: #e6edf3;
    --muted: #8b949e;
    --accent: #58a6ff;
    --accent-soft: rgba(88, 166, 255, 0.16);
    --marker: #f87171;
    --marker-ring: rgba(248, 113, 113, 0.32);
    --code-bg: #0d1117;
    --shadow: 0 2px 8px rgba(0, 0, 0, 0.35);
  }}
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0;
  font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  background: var(--bg);
  color: var(--text);
  line-height: 1.5;
}}
header {{
  background: var(--surface);
  border-bottom: 1px solid var(--border);
  padding: 14px 20px;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}}
.brand {{
  display: flex;
  flex-direction: column;
  gap: 2px;
}}
.brand h1 {{
  margin: 0;
  font-size: 17px;
  font-weight: 650;
  letter-spacing: -0.01em;
}}
.meta {{
  font-size: 13px;
  color: var(--muted);
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
}}
.controls {{
  display: flex;
  align-items: center;
  gap: 8px;
}}
button {{
  font: inherit;
  font-size: 13px;
  padding: 6px 12px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--surface-alt);
  color: var(--text);
  cursor: pointer;
}}
button:hover:not(:disabled) {{
  border-color: var(--accent);
}}
button:disabled {{
  opacity: 0.45;
  cursor: not-allowed;
}}
.pill {{
  border-radius: 999px;
  padding: 4px 11px;
  font-size: 12px;
  background: var(--surface);
}}
.pill.active {{
  background: var(--accent-soft);
  border-color: var(--accent);
  color: var(--accent);
  font-weight: 600;
}}
.filter-bar {{
  padding: 10px 20px;
  border-bottom: 1px solid var(--border);
  background: var(--surface);
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}}
.filter-label {{
  font-size: 12px;
  color: var(--muted);
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  margin-right: 4px;
}}
.layout {{
  display: grid;
  grid-template-columns: 280px 1fr;
  min-height: calc(100vh - 115px);
}}
@media (max-width: 860px) {{
  .layout {{
    grid-template-columns: 1fr;
  }}
}}
.sidebar {{
  border-right: 1px solid var(--border);
  background: var(--surface);
  overflow-y: auto;
  max-height: calc(100vh - 115px);
}}
.turn-item {{
  width: 100%;
  text-align: left;
  border: none;
  border-bottom: 1px solid var(--border);
  border-radius: 0;
  background: transparent;
  padding: 10px 14px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}}
.turn-item:hover {{
  background: var(--surface-alt);
}}
.turn-item.active {{
  background: var(--accent-soft);
  border-left: 3px solid var(--accent);
  padding-left: 11px;
}}
.turn-row {{
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}}
.turn-name {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
  font-weight: 600;
}}
.badge {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  padding: 2px 7px;
  border-radius: 999px;
  background: var(--surface-alt);
  border: 1px solid var(--border);
}}
.turn-summary {{
  font-size: 12px;
  color: var(--muted);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}}
.stage {{
  padding: 20px;
  display: flex;
  flex-direction: column;
  gap: 16px;
  min-width: 0;
}}
.stage-head {{
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}}
.stage-title {{
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}}
.coord-badge {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
  padding: 3px 8px;
  border-radius: 6px;
  background: var(--marker-ring);
  color: var(--text);
  border: 1px solid var(--marker);
}}
.viewport-card {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 14px;
  box-shadow: var(--shadow);
  display: flex;
  justify-content: center;
  align-items: center;
  min-height: 260px;
}}
.shot-wrap {{
  position: relative;
  display: inline-block;
  max-width: 100%;
  line-height: 0;
}}
.shot-wrap img {{
  max-width: 100%;
  max-height: 62vh;
  height: auto;
  border-radius: 6px;
  border: 1px solid var(--border);
  display: block;
}}
.overlay-svg {{
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  pointer-events: none;
}}
.empty-state {{
  color: var(--muted);
  text-align: center;
  padding: 40px 20px;
  font-size: 14px;
}}
details.payload {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 12px 14px;
  box-shadow: var(--shadow);
}}
details.payload summary {{
  cursor: pointer;
  font-size: 13px;
  font-weight: 600;
  color: var(--text);
}}
.kv-grid {{
  display: flex;
  flex-wrap: wrap;
  gap: 14px;
  margin: 10px 0;
  font-size: 12px;
  color: var(--muted);
}}
pre {{
  margin: 8px 0 0;
  padding: 12px;
  border-radius: 8px;
  background: var(--code-bg);
  border: 1px solid var(--border);
  overflow-x: auto;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
  line-height: 1.45;
}}
.kbd {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  padding: 2px 6px;
  border-radius: 4px;
  border: 1px solid var(--border);
  background: var(--surface-alt);
  color: var(--muted);
}}
</style>
</head>
<body>
<header>
  <div class="brand">
    <h1>{machine_esc} / {session_esc}</h1>
    <div class="meta">
      <span>Created: {created_esc}</span>
      <span id="turn-total">{turn_count} turn(s)</span>
      <span>Offline report</span>
    </div>
  </div>
  <div class="controls">
    <button id="btn-prev" type="button" aria-label="Previous turn">&larr; Prev</button>
    <span id="turn-counter" class="meta">0 / 0</span>
    <button id="btn-next" type="button" aria-label="Next turn">Next &rarr;</button>
    <span class="kbd">&larr; / &rarr;</span>
  </div>
</header>
<div class="filter-bar" id="filter-bar">
  <span class="filter-label">Filter</span>
</div>
<div class="layout">
  <aside class="sidebar" id="turn-list"></aside>
  <main class="stage" id="stage"></main>
</div>
<script id="trajectory-data" type="application/json">{embedded_json}</script>
<script>
(function () {{
  const dataEl = document.getElementById("trajectory-data");
  const session = JSON.parse(dataEl.textContent || "{{}}");
  const allTurns = Array.isArray(session.turns) ? session.turns : [];
  let activeFilter = "all";
  let filteredTurns = allTurns.slice();
  let selectedIdx = 0;

  const filterBar = document.getElementById("filter-bar");
  const turnList = document.getElementById("turn-list");
  const stage = document.getElementById("stage");
  const btnPrev = document.getElementById("btn-prev");
  const btnNext = document.getElementById("btn-next");
  const counter = document.getElementById("turn-counter");

  function summarizeAction(turn) {{
    const a = turn.action && typeof turn.action === "object" ? turn.action : {{}};
    if (typeof a.x === "number" && typeof a.y === "number") {{
      const btn = a.button ? " [" + a.button + "]" : "";
      return "(" + a.x + ", " + a.y + ")" + btn;
    }}
    if (
      typeof a.start_x === "number" &&
      typeof a.start_y === "number" &&
      typeof a.end_x === "number" &&
      typeof a.end_y === "number"
    ) {{
      return "(" + a.start_x + "," + a.start_y + ") -> (" + a.end_x + "," + a.end_y + ")";
    }}
    if (typeof a.text === "string") {{
      return a.text.length > 36 ? a.text.slice(0, 36) + "..." : a.text;
    }}
    if (Array.isArray(a.keys)) {{
      return a.keys.join("+");
    }}
    if (a.scroll_direction) {{
      return a.scroll_direction + (a.scroll_amount != null ? " x" + a.scroll_amount : "");
    }}
    return turn.has_screenshot ? "screenshot (" + turn.screenshot_bytes + " B)" : "no screenshot";
  }}

  function buildFilters() {{
    while (filterBar.children.length > 1) {{
      filterBar.removeChild(filterBar.lastChild);
    }}
    const counts = session.action_counts || {{}};
    const entries = [["all", allTurns.length]].concat(Object.entries(counts));
    entries.forEach(function (pair) {{
      const key = pair[0];
      const count = pair[1];
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "pill" + (activeFilter === key ? " active" : "");
      btn.textContent = (key === "all" ? "All" : key) + " (" + count + ")";
      btn.addEventListener("click", function () {{
        activeFilter = key;
        filteredTurns = key === "all"
          ? allTurns.slice()
          : allTurns.filter(function (t) {{ return t.action_type === key; }});
        selectedIdx = 0;
        buildFilters();
        renderAll();
      }});
      filterBar.appendChild(btn);
    }});
  }}

  function buildSidebar() {{
    turnList.textContent = "";
    if (filteredTurns.length === 0) {{
      const empty = document.createElement("div");
      empty.className = "empty-state";
      empty.textContent = "No matching turns.";
      turnList.appendChild(empty);
      return;
    }}
    filteredTurns.forEach(function (turn, idx) {{
      const item = document.createElement("button");
      item.type = "button";
      item.className = "turn-item" + (idx === selectedIdx ? " active" : "");

      const row = document.createElement("div");
      row.className = "turn-row";

      const name = document.createElement("span");
      name.className = "turn-name";
      name.textContent = turn.name;

      const badge = document.createElement("span");
      badge.className = "badge";
      badge.textContent = turn.action_type;

      row.appendChild(name);
      row.appendChild(badge);

      const summary = document.createElement("div");
      summary.className = "turn-summary";
      summary.textContent = summarizeAction(turn);

      item.appendChild(row);
      item.appendChild(summary);
      item.addEventListener("click", function () {{
        selectedIdx = idx;
        renderAll();
      }});
      turnList.appendChild(item);
    }});
  }}

  function drawOverlay(svg, action, width, height) {{
    while (svg.firstChild) {{
      svg.removeChild(svg.firstChild);
    }}
    if (!action || typeof action !== "object" || !width || !height) {{
      return;
    }}
    const ns = "http://www.w3.org/2000/svg";
    svg.setAttribute("viewBox", "0 0 " + width + " " + height);

    function addCircle(cx, cy, r, fill, stroke, sw) {{
      const c = document.createElementNS(ns, "circle");
      c.setAttribute("cx", String(cx));
      c.setAttribute("cy", String(cy));
      c.setAttribute("r", String(r));
      c.setAttribute("fill", fill);
      if (stroke) {{
        c.setAttribute("stroke", stroke);
        c.setAttribute("stroke-width", String(sw || 2));
      }}
      svg.appendChild(c);
    }}

    if (typeof action.x === "number" && typeof action.y === "number") {{
      const rOuter = Math.max(10, Math.min(width, height) * 0.024);
      const rInner = Math.max(4, rOuter * 0.35);
      addCircle(action.x, action.y, rOuter, "rgba(239, 68, 68, 0.25)", "#ef4444", Math.max(2, rOuter * 0.14));
      addCircle(action.x, action.y, rInner, "#ef4444", "#ffffff", Math.max(1.5, rOuter * 0.09));
    }} else if (
      typeof action.start_x === "number" &&
      typeof action.start_y === "number" &&
      typeof action.end_x === "number" &&
      typeof action.end_y === "number"
    ) {{
      const line = document.createElementNS(ns, "line");
      line.setAttribute("x1", String(action.start_x));
      line.setAttribute("y1", String(action.start_y));
      line.setAttribute("x2", String(action.end_x));
      line.setAttribute("y2", String(action.end_y));
      line.setAttribute("stroke", "#ef4444");
      line.setAttribute("stroke-width", String(Math.max(3, Math.min(width, height) * 0.004)));
      line.setAttribute("stroke-dasharray", "8 5");
      svg.appendChild(line);
      const r = Math.max(6, Math.min(width, height) * 0.012);
      addCircle(action.start_x, action.start_y, r, "#ffffff", "#ef4444", 3);
      addCircle(action.end_x, action.end_y, r, "#ef4444", "#ffffff", 2);
    }}
  }}

  function buildStage() {{
    stage.textContent = "";
    const total = filteredTurns.length;
    btnPrev.disabled = total === 0 || selectedIdx <= 0;
    btnNext.disabled = total === 0 || selectedIdx >= total - 1;
    counter.textContent = total === 0 ? "0 / 0" : (selectedIdx + 1) + " / " + total;

    if (total === 0) {{
      const empty = document.createElement("div");
      empty.className = "viewport-card empty-state";
      empty.textContent = allTurns.length === 0
        ? "No recorded turns in this session."
        : "No turns match the selected action filter.";
      stage.appendChild(empty);
      return;
    }}

    const turn = filteredTurns[selectedIdx];
    const head = document.createElement("div");
    head.className = "stage-head";

    const title = document.createElement("div");
    title.className = "stage-title";

    const nameEl = document.createElement("strong");
    nameEl.textContent = turn.name;
    title.appendChild(nameEl);

    const typeBadge = document.createElement("span");
    typeBadge.className = "badge";
    typeBadge.textContent = turn.action_type;
    title.appendChild(typeBadge);

    const a = turn.action && typeof turn.action === "object" ? turn.action : null;
    if (a && typeof a.x === "number" && typeof a.y === "number") {{
      const coord = document.createElement("span");
      coord.className = "coord-badge";
      coord.textContent = "x=" + a.x + ", y=" + a.y;
      title.appendChild(coord);
    }} else if (
      a &&
      typeof a.start_x === "number" &&
      typeof a.start_y === "number" &&
      typeof a.end_x === "number" &&
      typeof a.end_y === "number"
    ) {{
      const coord = document.createElement("span");
      coord.className = "coord-badge";
      coord.textContent = "(" + a.start_x + ", " + a.start_y + ") -> (" + a.end_x + ", " + a.end_y + ")";
      title.appendChild(coord);
    }}

    head.appendChild(title);
    stage.appendChild(head);

    const card = document.createElement("div");
    card.className = "viewport-card";
    if (turn.screenshot_data_uri) {{
      const wrap = document.createElement("div");
      wrap.className = "shot-wrap";

      const img = document.createElement("img");
      img.alt = turn.name + " screenshot";
      img.src = turn.screenshot_data_uri;

      const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      svg.setAttribute("class", "overlay-svg");

      img.addEventListener("load", function () {{
        drawOverlay(svg, turn.action, img.naturalWidth, img.naturalHeight);
      }});

      wrap.appendChild(img);
      wrap.appendChild(svg);
      card.appendChild(wrap);
    }} else {{
      const noShot = document.createElement("div");
      noShot.className = "empty-state";
      noShot.textContent = "No screenshot captured for " + turn.name + ".";
      card.appendChild(noShot);
    }}
    stage.appendChild(card);

    const details = document.createElement("details");
    details.className = "payload";
    details.open = true;

    const summary = document.createElement("summary");
    summary.textContent = "Turn payload";
    details.appendChild(summary);

    const kv = document.createElement("div");
    kv.className = "kv-grid";
    const metaItems = [
      ["Turn", String(turn.turn)],
      ["Action", turn.action_type],
      ["Call ID", turn.call_id || "-"],
      ["Model", turn.model || "-"],
      ["Created", turn.created_at != null ? new Date(turn.created_at * 1000).toISOString() : "-"],
      ["Screenshot", turn.has_screenshot ? turn.screenshot_bytes + " bytes" : "none"]
    ];
    metaItems.forEach(function (entry) {{
      const span = document.createElement("span");
      span.textContent = entry[0] + ": " + entry[1];
      kv.appendChild(span);
    }});
    details.appendChild(kv);

    const pre = document.createElement("pre");
    const code = document.createElement("code");
    code.textContent = JSON.stringify(turn.action, null, 2);
    pre.appendChild(code);
    details.appendChild(pre);

    stage.appendChild(details);
  }}

  function renderAll() {{
    buildSidebar();
    buildStage();
  }}

  btnPrev.addEventListener("click", function () {{
    if (selectedIdx > 0) {{
      selectedIdx -= 1;
      renderAll();
    }}
  }});

  btnNext.addEventListener("click", function () {{
    if (selectedIdx < filteredTurns.length - 1) {{
      selectedIdx += 1;
      renderAll();
    }}
  }});

  document.addEventListener("keydown", function (ev) {{
    if (ev.target && (ev.target.tagName === "INPUT" || ev.target.tagName === "TEXTAREA")) {{
      return;
    }}
    if (ev.key === "ArrowLeft" && selectedIdx > 0) {{
      selectedIdx -= 1;
      renderAll();
    }} else if (ev.key === "ArrowRight" && selectedIdx < filteredTurns.length - 1) {{
      selectedIdx += 1;
      renderAll();
    }}
  }});

  buildFilters();
  renderAll();
}})();
</script>
</body>
</html>
"##,
        turn_count = export.turn_count,
    )
}

/// Exports a trajectory session directory to a standalone HTML report or JSON summary.
///
/// When `out_path` is `None`, writes `<session>.html` or `<session>.json` beside
/// the session directory. Returns `(written_path, turn_count, bytes_written)`.
pub fn export_session(
    session: &Path,
    out_path: Option<&Path>,
    format: ExportFormat,
) -> Result<(PathBuf, usize, usize), CuaError> {
    let export = load_session(session)?;
    let dest = match out_path {
        Some(p) => p.to_path_buf(),
        None => {
            let name = session
                .file_name()
                .ok_or_else(|| CuaError::InvalidArgument("bad session path".into()))?;
            session.with_file_name(format!("{}.{}", name.to_string_lossy(), format.extension()))
        }
    };

    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p).map_err(internal)?;
            p
        }
        _ => Path::new("."),
    };

    let bytes = match format {
        ExportFormat::Html => render_html(&export).into_bytes(),
        ExportFormat::Json => {
            let mut v = serde_json::to_vec_pretty(&export)?;
            v.push(b'\n');
            v
        }
    };

    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(internal)?;
    tmp.write_all(&bytes).map_err(internal)?;
    tmp.flush().map_err(internal)?;
    tmp.persist(&dest).map_err(|e| internal(e.error))?;

    Ok((dest, export.turn_count, bytes.len()))
}

/// `cua trajectory export`.
pub fn cmd_export(
    target: Option<String>,
    out_path: Option<PathBuf>,
    format: ExportFormat,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let Some(session) = resolve(target.as_deref()) else {
        let label = target.map(|t| format!(" for '{t}'")).unwrap_or_default();
        return Err(CuaError::NotFound(format!(
            "no trajectory session found{label}"
        )));
    };
    let (path, turns, bytes) = export_session(&session, out_path.as_deref(), format)?;
    if json {
        util::json_line(
            out,
            &serde_json::json!({
                "path": path.display().to_string(),
                "format": format.as_str(),
                "turns": turns,
                "bytes": bytes,
            }),
        );
    } else {
        line(
            out,
            format!(
                "Exported {turns} turn(s) to {} ({bytes} bytes)",
                path.display()
            ),
        );
    }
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

    fn write_turn(
        session: &Path,
        name: &str,
        action: serde_json::Value,
        screenshot: Option<&[u8]>,
    ) {
        let dir = session.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(png) = screenshot {
            std::fs::write(dir.join("screenshot.png"), png).unwrap();
        }
        let payload = serde_json::json!({
            "model": "cua-cli",
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 1_760_000_000i64,
                "status": "completed",
                "model": "cua-cli",
                "output": [{
                    "type": "computer_call",
                    "id": format!("call_{name}"),
                    "call_id": format!("call_{name}"),
                    "action": action,
                    "pending_safety_checks": [],
                    "status": "completed",
                }],
            },
        });
        std::fs::write(
            dir.join(format!("{name}_agent_response.json")),
            serde_json::to_vec_pretty(&payload).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn load_session_orders_turns_numerically_and_counts_actions() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("dev").join("20261129-120000");
        std::fs::create_dir_all(&s).unwrap();
        write_turn(
            &s,
            "turn_100",
            serde_json::json!({"type": "screenshot"}),
            Some(b"\x89PNG\r\n\x1a\n100"),
        );
        write_turn(
            &s,
            "turn_001",
            serde_json::json!({"type": "click", "x": 640, "y": 360, "button": "left"}),
            Some(b"\x89PNG\r\n\x1a\n001"),
        );
        write_turn(
            &s,
            "turn_020",
            serde_json::json!({"type": "click", "x": 120, "y": 80, "button": "left"}),
            None,
        );

        let exp = load_session(&s).unwrap();
        assert_eq!(exp.machine, "dev");
        assert_eq!(exp.session, "20261129-120000");
        assert_eq!(exp.created, "2026-11-29T12:00:00");
        assert_eq!(exp.turn_count, 3);
        let turn_nums: Vec<u32> = exp.turns.iter().map(|t| t.turn).collect();
        assert_eq!(turn_nums, vec![1, 20, 100]);
        assert_eq!(exp.action_counts.get("click"), Some(&2));
        assert_eq!(exp.action_counts.get("screenshot"), Some(&1));
        assert!(exp.turns[0].has_screenshot);
        assert_eq!(exp.turns[0].screenshot_bytes, 11);
        assert!(!exp.turns[1].has_screenshot);
        assert_eq!(exp.turns[1].screenshot_bytes, 0);
        assert_eq!(exp.turns[0].call_id.as_deref(), Some("call_turn_001"));
        assert_eq!(exp.turns[0].model.as_deref(), Some("cua-cli"));
        assert_eq!(exp.turns[0].created_at, Some(1_760_000_000));
    }

    #[test]
    fn load_session_missing_directory_returns_not_found() {
        let d = tempfile::tempdir().unwrap();
        let err = load_session(&d.path().join("does-not-exist")).unwrap_err();
        assert!(matches!(err, CuaError::NotFound(_)), "got {err:?}");
    }

    #[test]
    fn load_session_tolerates_malformed_json_and_empty_screenshots() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("box").join("20261129-120100");
        std::fs::create_dir_all(s.join("turn_001")).unwrap();
        std::fs::write(
            s.join("turn_001/turn_001_agent_response.json"),
            b"{not json",
        )
        .unwrap();
        std::fs::write(s.join("turn_001/screenshot.png"), b"").unwrap();
        std::fs::create_dir_all(s.join("turn_002")).unwrap();

        let exp = load_session(&s).unwrap();
        assert_eq!(exp.turn_count, 2);
        for t in &exp.turns {
            assert_eq!(t.action_type, "unknown");
            assert!(!t.has_screenshot);
            assert_eq!(t.screenshot_bytes, 0);
        }
        assert_eq!(exp.action_counts.get("unknown"), Some(&2));
    }

    #[test]
    fn load_and_render_empty_session() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("dev").join("20261129-120200");
        std::fs::create_dir_all(&s).unwrap();
        let exp = load_session(&s).unwrap();
        assert_eq!(exp.turn_count, 0);
        assert!(exp.turns.is_empty());
        assert!(exp.action_counts.is_empty());
        let html = render_html(&exp);
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("0 turn(s)"));
    }

    #[test]
    fn render_html_is_offline_embeds_png_and_escapes_untrusted_text() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("dev").join("20261129-120300");
        std::fs::create_dir_all(&s).unwrap();
        let fake_png = b"\x89PNG\r\n\x1a\nfake-image-bytes";
        write_turn(
            &s,
            "turn_001",
            serde_json::json!({"type": "click", "x": 320, "y": 240, "button": "left"}),
            Some(fake_png),
        );
        write_turn(
            &s,
            "turn_002",
            serde_json::json!({
                "type": "type",
                "text": "</script><img src=x onerror=alert(1)>\u{2028}\u{2029}",
            }),
            None,
        );

        let mut exp = load_session(&s).unwrap();
        exp.machine = "<script>alert('xss')</script>".into();

        let html = render_html(&exp);
        assert!(html.starts_with("<!DOCTYPE html>"));
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(fake_png);
        assert!(html.contains(&format!("data:image/png;base64,{expected_b64}")));
        assert!(html.contains("prefers-color-scheme: dark"));
        assert!(html.contains("ArrowLeft"));
        assert!(html.contains("ArrowRight"));
        // Zero external scripts, stylesheets, or https fetches.
        assert!(!html.contains("https://"));
        assert!(!html.contains("<script src="));
        assert!(!html.contains("<link "));
        // Untrusted strings must be escaped in HTML and embedded JSON.
        assert!(!html.contains("<script>alert('xss')</script>"));
        assert!(html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"));
        assert!(!html.contains("</script><img"));
        assert!(html.contains("\\u003c/script\\u003e\\u003cimg"));
        assert!(html.contains("\\u2028\\u2029"));
    }

    #[test]
    fn export_session_writes_default_and_custom_html_and_json() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("dev").join("20261129-120400");
        std::fs::create_dir_all(&s).unwrap();
        record_turn(
            &s,
            "click",
            serde_json::json!({"x": 400, "y": 300, "button": "left"}),
            Some(b"\x89PNG\r\n\x1a\nabc"),
        )
        .unwrap();

        let (default_html, turns, bytes) = export_session(&s, None, ExportFormat::Html).unwrap();
        assert_eq!(default_html, s.with_file_name("20261129-120400.html"));
        assert_eq!(turns, 1);
        assert!(bytes > 0);
        assert_eq!(std::fs::read(&default_html).unwrap().len(), bytes);

        let nested_json = d.path().join("out").join("nested").join("trace.json");
        let (written_json, turns_j, bytes_j) =
            export_session(&s, Some(&nested_json), ExportFormat::Json).unwrap();
        assert_eq!(written_json, nested_json);
        assert_eq!(turns_j, 1);
        assert!(bytes_j > 0);

        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written_json).unwrap()).unwrap();
        assert_eq!(parsed["machine"], "dev");
        assert_eq!(parsed["session"], "20261129-120400");
        assert_eq!(parsed["turn_count"], 1);
        assert_eq!(parsed["action_counts"]["click"], 1);
        assert_eq!(parsed["turns"][0]["action_type"], "click");
        assert_eq!(parsed["turns"][0]["has_screenshot"], true);
        assert!(parsed["turns"][0].get("screenshot_png").is_none());
    }

    #[test]
    fn cmd_export_supports_human_and_json_output_and_reports_missing() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("dev").join("20261129-120500");
        std::fs::create_dir_all(&s).unwrap();
        record_turn(&s, "screenshot", serde_json::json!({}), Some(b"pngdata")).unwrap();

        let out_html = d.path().join("report.html");
        let mut buf = Vec::new();
        let code = cmd_export(
            Some(s.display().to_string()),
            Some(out_html.clone()),
            ExportFormat::Html,
            false,
            &mut buf,
        )
        .unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Exported 1 turn(s) to"));
        assert!(text.contains(&out_html.display().to_string()));

        let out_json = d.path().join("summary.json");
        let mut jbuf = Vec::new();
        let code_j = cmd_export(
            Some(s.display().to_string()),
            Some(out_json.clone()),
            ExportFormat::Json,
            true,
            &mut jbuf,
        )
        .unwrap();
        assert_eq!(code_j, 0);
        let v: serde_json::Value = serde_json::from_slice(&jbuf).unwrap();
        assert_eq!(v["path"], out_json.display().to_string());
        assert_eq!(v["format"], "json");
        assert_eq!(v["turns"], 1);
        assert!(v["bytes"].as_u64().unwrap() > 0);

        let mut err_buf = Vec::new();
        let err = cmd_export(
            Some("nonexistent-session-xyz-99999".into()),
            None,
            ExportFormat::Html,
            false,
            &mut err_buf,
        )
        .unwrap_err();
        assert!(matches!(err, CuaError::NotFound(_)), "got {err:?}");
    }
}
