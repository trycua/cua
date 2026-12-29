//! Async QMP (QEMU Machine Protocol) client.
//!
//! Gives agentless access to a VM: framebuffer screenshots, keyboard/mouse
//! injection, power and pause control, and internal snapshots.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

use crate::error::{Result, VmmError};

const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an internal snapshot may take: QEMU answers only once all of the
/// VM's memory is written to its disk or read back.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(600);
/// `max-bandwidth` for migrations to a local file: 1 TiB/s, no limit.
const UNTHROTTLED: u64 = 1 << 40;

/// One negotiated QMP session.
pub struct QmpClient {
    reader: BufReader<Reader>,
    writer: Writer,
    /// Asynchronous events received while waiting for command replies.
    pub events: Vec<Value>,
}

impl QmpClient {
    /// Connect to `addr` (`unix:<path>` for a unix socket, `pipe:<name>`
    /// for a Windows named pipe, else `127.0.0.1:port`) and negotiate
    /// capabilities.
    pub async fn connect(addr: &str) -> Result<Self> {
        let timed_out = |_| VmmError::Qmp(format!("connect to {addr} timed out"));
        let failed = |e: std::io::Error| VmmError::Qmp(format!("connect to {addr}: {e}"));
        #[cfg(windows)]
        if let Some(name) = addr.strip_prefix("pipe:") {
            let path = format!(r"\\.\pipe\{name}");
            let pipe = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(&path) {
                        Ok(p) => return Ok(p),
                        // All instances busy: try again shortly.
                        Err(e) if e.raw_os_error() == Some(231) => {
                            tokio::time::sleep(Duration::from_millis(50)).await
                        }
                        Err(e) => return Err(e),
                    }
                }
            })
            .await
            .map_err(timed_out)?
            .map_err(failed)?;
            let (r, w) = tokio::io::split(pipe);
            return Self::negotiate(Box::new(r), Box::new(w)).await;
        }
        let (r, w): (Reader, Writer) = match addr.strip_prefix("unix:") {
            #[cfg(unix)]
            Some(path) => {
                let stream = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::UnixStream::connect(path),
                )
                .await
                .map_err(timed_out)?
                .map_err(failed)?;
                let (r, w) = stream.into_split();
                (Box::new(r), Box::new(w))
            }
            #[cfg(not(unix))]
            Some(_) => {
                return Err(VmmError::Qmp(format!(
                    "{addr}: unix sockets are for Unix hosts"
                )));
            }
            None => {
                let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
                    .await
                    .map_err(timed_out)?
                    .map_err(failed)?;
                let (r, w) = stream.into_split();
                (Box::new(r), Box::new(w))
            }
        };
        Self::negotiate(r, w).await
    }

    async fn negotiate(r: Reader, w: Writer) -> Result<Self> {
        let mut c = Self {
            reader: BufReader::new(r),
            writer: w,
            events: Vec::new(),
        };
        let greeting = c.read_msg(IO_TIMEOUT).await?;
        if greeting.get("QMP").is_none() {
            return Err(VmmError::Qmp(format!("unexpected greeting: {greeting}")));
        }
        c.execute("qmp_capabilities", None).await?;
        Ok(c)
    }

    /// Connect, retrying until `timeout` (QEMU opens the socket slightly after
    /// the process starts).
    pub async fn connect_retry(addr: &str, timeout: Duration) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match Self::connect(addr).await {
                Ok(c) => return Ok(c),
                Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
    }

    async fn read_msg(&mut self, limit: Duration) -> Result<Value> {
        let mut line = String::new();
        let n = tokio::time::timeout(limit, self.reader.read_line(&mut line))
            .await
            .map_err(|_| VmmError::Qmp("timed out waiting for QEMU".into()))??;
        if n == 0 {
            return Err(VmmError::Qmp("connection closed by QEMU".into()));
        }
        Ok(serde_json::from_str(&line)?)
    }

    /// Execute a command and return its `return` value.
    pub async fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        self.execute_within(command, arguments, IO_TIMEOUT).await
    }

    /// [`Self::execute`] for a command QEMU may need up to `limit` to answer.
    async fn execute_within(
        &mut self,
        command: &str,
        arguments: Option<Value>,
        limit: Duration,
    ) -> Result<Value> {
        let msg = encode(command, arguments);
        self.writer.write_all(msg.as_bytes()).await?;
        self.writer.flush().await?;
        loop {
            let v = self.read_msg(limit).await?;
            if v.get("event").is_some() {
                self.events.push(v);
                continue;
            }
            return decode_reply(v);
        }
    }

    /// Run a human-monitor (HMP) command; returns its text output.
    pub async fn hmp(&mut self, command_line: &str) -> Result<String> {
        self.hmp_within(command_line, IO_TIMEOUT).await
    }

    async fn hmp_within(&mut self, command_line: &str, limit: Duration) -> Result<String> {
        let v = self
            .execute_within(
                "human-monitor-command",
                Some(json!({ "command-line": command_line })),
                limit,
            )
            .await?;
        Ok(v.as_str().unwrap_or_default().to_string())
    }

    /// `query-status` → e.g. `"running"`, `"paused"`, `"shutdown"`.
    pub async fn status(&mut self) -> Result<String> {
        let v = self.execute("query-status", None).await?;
        Ok(v.get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    /// Save the framebuffer to a PNG file (path is on the host).
    pub async fn screendump(&mut self, path: &Path) -> Result<()> {
        self.execute(
            "screendump",
            Some(json!({ "filename": path.display().to_string(), "format": "png" })),
        )
        .await?;
        Ok(())
    }

    /// Save the framebuffer as a binary PPM (P6) file: raw pixels a caller can
    /// look at without decoding PNG.
    pub async fn screendump_ppm(&mut self, path: &Path) -> Result<()> {
        self.execute(
            "screendump",
            Some(json!({ "filename": path.display().to_string(), "format": "ppm" })),
        )
        .await?;
        Ok(())
    }

    /// Press and release a combination of QEMU qcodes (e.g. `["ctrl","alt","delete"]`).
    pub async fn send_keys(&mut self, qcodes: &[&str]) -> Result<()> {
        let keys: Vec<Value> = qcodes
            .iter()
            .map(|k| json!({"type": "qcode", "data": k}))
            .collect();
        self.execute("send-key", Some(json!({ "keys": keys })))
            .await?;
        Ok(())
    }

    /// Move the absolute pointer (`x`,`y` in 0..=32767 tablet units) and
    /// optionally click `button` (`left`/`right`/`middle`).
    pub async fn pointer(&mut self, x: u32, y: u32, button: Option<&str>) -> Result<()> {
        let mut events = vec![
            json!({"type": "abs", "data": {"axis": "x", "value": x}}),
            json!({"type": "abs", "data": {"axis": "y", "value": y}}),
        ];
        if let Some(b) = button {
            events.push(json!({"type": "btn", "data": {"down": true, "button": b}}));
        }
        self.execute("input-send-event", Some(json!({ "events": events })))
            .await?;
        if let Some(b) = button {
            let up = json!([{"type": "btn", "data": {"down": false, "button": b}}]);
            self.execute("input-send-event", Some(json!({ "events": up })))
                .await?;
        }
        Ok(())
    }

    /// ACPI power button.
    pub async fn system_powerdown(&mut self) -> Result<()> {
        self.execute("system_powerdown", None).await.map(|_| ())
    }
    /// Pause vCPUs.
    pub async fn stop(&mut self) -> Result<()> {
        self.execute("stop", None).await.map(|_| ())
    }
    /// Resume vCPUs.
    pub async fn cont(&mut self) -> Result<()> {
        self.execute("cont", None).await.map(|_| ())
    }
    /// Terminate QEMU immediately.
    pub async fn quit(&mut self) -> Result<()> {
        // The connection may drop before the reply arrives.
        match self.execute("quit", None).await {
            Ok(_) | Err(VmmError::Qmp(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Internal snapshot of RAM + device state + disks (`savevm`). HMP reports
    /// failures as text, so non-empty output is treated as an error.
    pub async fn savevm(&mut self, name: &str) -> Result<()> {
        self.snapshot_command("savevm", name).await
    }
    pub async fn loadvm(&mut self, name: &str) -> Result<()> {
        self.snapshot_command("loadvm", name).await
    }
    pub async fn delvm(&mut self, name: &str) -> Result<()> {
        self.snapshot_command("delvm", name).await
    }

    async fn snapshot_command(&mut self, verb: &str, name: &str) -> Result<()> {
        hmp_ok(
            self.hmp_within(&format!("{verb} {name}"), SNAPSHOT_TIMEOUT)
                .await?,
        )
    }

    /// Migration capabilities this QEMU knows (`query-migrate-capabilities`).
    pub async fn migrate_capabilities(&mut self) -> Result<Vec<String>> {
        let v = self.execute("query-migrate-capabilities", None).await?;
        Ok(v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.get("capability").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Sets migration capabilities (`migrate-set-capabilities`).
    pub async fn set_migrate_capabilities(&mut self, caps: &[(&str, bool)]) -> Result<()> {
        let caps: Vec<Value> = caps
            .iter()
            .map(|(c, on)| json!({"capability": c, "state": on}))
            .collect();
        self.execute(
            "migrate-set-capabilities",
            Some(json!({ "capabilities": caps })),
        )
        .await
        .map(|_| ())
    }

    /// Writes the VM's state to `path` (`migrate` to a `file:` URI) and
    /// waits for it. The VM is left paused (`postmigrate`). Unthrottled:
    /// QEMU caps migration at 128 MiB/s by default, sized for networks.
    pub async fn migrate_to_file(&mut self, path: &Path, timeout: Duration) -> Result<()> {
        self.execute(
            "migrate-set-parameters",
            Some(json!({ "max-bandwidth": UNTHROTTLED })),
        )
        .await?;
        self.execute(
            "migrate",
            Some(json!({ "uri": format!("file:{}", path.display()) })),
        )
        .await?;
        self.wait_migration(timeout).await
    }

    /// Loads state written by [`Self::migrate_to_file`] into a QEMU started
    /// with `-incoming defer`, and waits for it. The VM is left paused.
    pub async fn migrate_from_file(&mut self, path: &Path, timeout: Duration) -> Result<()> {
        self.execute(
            "migrate-incoming",
            Some(json!({ "uri": format!("file:{}", path.display()) })),
        )
        .await?;
        self.wait_migration(timeout).await
    }

    /// Cancels a migration that runs and waits until it is over: one that
    /// went on would stop the VM again when it completes.
    pub async fn abandon_migration(&mut self, timeout: Duration) -> Result<()> {
        self.execute("migrate_cancel", None).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let v = self.execute("query-migrate", None).await?;
            // No status: there never was one.
            if v.get("status").is_none() || migration_outcome(&v).is_some() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::Qmp(format!("migration did not end: {v}")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_migration(&mut self, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let v = self.execute("query-migrate", None).await?;
            match migration_outcome(&v) {
                Some(Ok(())) => return Ok(()),
                Some(Err(e)) => return Err(VmmError::Qmp(e)),
                None => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::Qmp(format!(
                    "migration did not finish in {}s: {v}",
                    timeout.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// `query-migrate`'s outcome: `None` while it runs (or before an incoming
/// one starts), `Some(Err)` when it failed.
pub fn migration_outcome(v: &Value) -> Option<std::result::Result<(), String>> {
    match v.get("status").and_then(Value::as_str) {
        Some("completed") => Some(Ok(())),
        Some(s @ ("failed" | "cancelled")) => Some(Err(format!(
            "migration {s}: {}",
            v.get("error-desc")
                .and_then(Value::as_str)
                .unwrap_or("no detail")
        ))),
        _ => None,
    }
}

fn hmp_ok(out: String) -> Result<()> {
    let t = out.trim();
    if t.is_empty() {
        Ok(())
    } else {
        Err(VmmError::Qmp(t.to_string()))
    }
}

/// Encode one QMP command line.
pub fn encode(command: &str, arguments: Option<Value>) -> String {
    let mut msg = json!({ "execute": command });
    if let Some(a) = arguments {
        msg["arguments"] = a;
    }
    format!("{msg}\n")
}

/// Turn a QMP reply into `Ok(return)` / `Err(error.desc)`.
pub fn decode_reply(v: Value) -> Result<Value> {
    if let Some(err) = v.get("error") {
        let class = err.get("class").and_then(Value::as_str).unwrap_or("Error");
        let desc = err
            .get("desc")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(VmmError::Qmp(format!("{class}: {desc}")));
    }
    Ok(v.get("return").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Saving a large VM's memory takes minutes; giving up on it would leave
    /// a snapshot nothing records.
    #[tokio::test(start_paused = true)]
    async fn a_snapshot_may_take_minutes_and_another_command_may_not() {
        let (host, qemu) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(qemu);
            let mut r = BufReader::new(r);
            w.write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            while r.read_line(&mut line).await.unwrap() > 0 {
                let reply: &[u8] = if line.contains("qmp_capabilities") {
                    b"{\"return\":{}}\n"
                } else {
                    tokio::time::sleep(Duration::from_secs(120)).await;
                    b"{\"return\":\"\"}\n"
                };
                if w.write_all(reply).await.is_err() {
                    return;
                }
                line.clear();
            }
        });
        let (r, w) = tokio::io::split(host);
        let mut q = QmpClient::negotiate(Box::new(r), Box::new(w))
            .await
            .unwrap();
        q.savevm("s").await.unwrap();
        q.loadvm("s").await.unwrap();
        q.delvm("s").await.unwrap();
        let e = q.stop().await.unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
    }

    #[test]
    fn encodes_commands_with_and_without_arguments() {
        assert_eq!(encode("stop", None), "{\"execute\":\"stop\"}\n");
        let e = encode("screendump", Some(json!({"filename": "/x.png"})));
        let v: Value = serde_json::from_str(&e).unwrap();
        assert_eq!(v["arguments"]["filename"], "/x.png");
    }

    #[test]
    fn migration_outcomes() {
        assert_eq!(migration_outcome(&json!({})), None);
        assert_eq!(migration_outcome(&json!({"status": "active"})), None);
        assert_eq!(
            migration_outcome(&json!({"status": "completed"})),
            Some(Ok(()))
        );
        let e = migration_outcome(&json!({"status": "failed", "error-desc": "no space"}))
            .unwrap()
            .unwrap_err();
        assert!(e.contains("no space"), "{e}");
    }

    #[test]
    fn decodes_errors() {
        let err =
            decode_reply(json!({"error": {"class": "GenericError", "desc": "nope"}})).unwrap_err();
        assert!(err.to_string().contains("GenericError: nope"));
        assert_eq!(
            decode_reply(json!({"return": {"status": "running"}})).unwrap()["status"],
            "running"
        );
    }

    /// QMP over a unix socket (how a VM's QMP listens on a Unix host).
    #[cfg(unix)]
    #[tokio::test]
    async fn client_connects_over_a_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qmp.sock");
        let l = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n")
                .await
                .unwrap();
            let mut line = String::new();
            while r.read_line(&mut line).await.unwrap() > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                let reply = match v["execute"].as_str().unwrap() {
                    "qmp_capabilities" => json!({"return": {}}),
                    _ => json!({"return": {"status": "running", "running": true}}),
                };
                w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                line.clear();
            }
        });
        let mut c = QmpClient::connect(&format!("unix:{}", path.display()))
            .await
            .unwrap();
        assert_eq!(c.status().await.unwrap(), "running");
        assert!(
            QmpClient::connect(&format!("unix:{}", dir.path().join("none").display()))
                .await
                .is_err()
        );
    }

    /// Fake QMP server: greeting, capabilities, an interleaved event, replies.
    #[tokio::test]
    async fn client_negotiates_and_skips_events() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n")
                .await
                .unwrap();
            let mut line = String::new();
            while r.read_line(&mut line).await.unwrap() > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                let reply = match v["execute"].as_str().unwrap() {
                    "qmp_capabilities" => json!({"return": {}}),
                    "query-status" => {
                        w.write_all(b"{\"event\": \"RESUME\", \"timestamp\": {}}\n")
                            .await
                            .unwrap();
                        json!({"return": {"status": "running", "running": true}})
                    }
                    "human-monitor-command" => {
                        json!({"return": "Error: no block device can store vmstate\r\n"})
                    }
                    _ => json!({"error": {"class": "CommandNotFound", "desc": "x"}}),
                };
                w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                line.clear();
            }
        });
        let mut c = QmpClient::connect(&addr).await.unwrap();
        assert_eq!(c.status().await.unwrap(), "running");
        assert_eq!(c.events.len(), 1);
        assert!(
            c.savevm("x")
                .await
                .unwrap_err()
                .to_string()
                .contains("vmstate")
        );
        assert!(c.execute("bogus", None).await.is_err());
    }
}
