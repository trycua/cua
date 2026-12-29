//! Guest commands in a macOS Lume VM over `lume ssh`.
//!
//! `lume ssh <vm> <command>` handles the guest's password login, but it
//! merges the command's stderr into stdout, appends a newline of its own
//! and does not forward stdin. [`LumeSshExec`] keeps the exec contract
//! (separate stdout and stderr, the command's exit code) by running the
//! command under a small `/bin/sh` wrapper in the guest: stdout streams
//! live; stderr goes to a guest temp file and follows a framed trailer
//! (exit code, base64 stderr) once the command ends.

use async_trait::async_trait;
use base64::Engine as _;
use tokio::sync::mpsc;

use crate::error::{Result, VmmError};
use crate::exec::{
    ExecChunk, ExecOutput, ExecRequest, GuestExec, MAX_COLLECTED_OUTPUT, collect_output,
    shell_quote,
};

/// [`GuestExec`] over `lume ssh`. Stdin is not supported (`lume ssh` does
/// not forward it).
#[derive(Clone, Debug)]
pub struct LumeSshExec {
    /// The `lume` binary.
    pub program: String,
    /// Arguments before `lume`'s own: `lume`'s environment, when it needs
    /// one, through `env` ([`super::LumeCmd::wrapped`]).
    pub prefix: Vec<String>,
    /// VM name.
    pub vm: String,
}

impl LumeSshExec {
    /// `lume ssh` run as `lume` runs it: for the channel's own VM directory.
    pub fn from_lume(lume: &super::LumeCmd, vm: impl Into<String>) -> Self {
        let (program, prefix) = lume.wrapped();
        Self {
            program,
            prefix,
            vm: vm.into(),
        }
    }

    pub fn new(program: impl Into<String>, vm: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            prefix: Vec::new(),
            vm: vm.into(),
        }
    }

    /// The `lume` argv for `script` framed with `nonce`. Public for tests.
    pub fn argv(&self, req: &ExecRequest, nonce: &str) -> Vec<String> {
        let mut inner = String::new();
        for (k, v) in &req.env {
            inner.push_str(&format!("export {}={}; ", k, shell_quote(v)));
        }
        inner.push_str(&req.script);
        let wrapper = format!(
            "e=$(mktemp -t cua-exec) || exit 125; \
             ( /bin/sh -c {inner} ) 2>\"$e\"; rc=$?; \
             printf '\\036{marker}\\036%d\\036' \"$rc\"; \
             base64 < \"$e\"; rm -f \"$e\"; exit \"$rc\"",
            inner = shell_quote(&inner),
            marker = marker_name(nonce),
        );
        vec![
            "ssh".into(),
            // Our own timeout applies; lume's default (60 s) would cut
            // long commands short.
            "--timeout".into(),
            "0".into(),
            self.vm.clone(),
            format!("/bin/sh -c {}", shell_quote(&wrapper)),
        ]
    }
}

fn marker_name(nonce: &str) -> String {
    format!("CUA-EXEC-{nonce}")
}

fn nonce() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", t, std::process::id())
}

/// Splits the wrapper's stdout into the command's own stdout (forwarded as
/// it arrives) and the trailer after the marker.
struct Deframer {
    marker: Vec<u8>,
    /// Bytes not yet forwarded because they may start the marker.
    held: Vec<u8>,
    /// What follows the marker, once seen.
    trailer: Option<Trailer>,
}

/// The exit code and stderr after the marker, decoded as they arrive: stderr
/// can be as large as the guest likes.
#[derive(Default)]
struct Trailer {
    /// The exit code's text, up to its closing `\x1e`.
    code: Vec<u8>,
    code_ended: bool,
    /// Base64 that does not make a whole group of four yet.
    group: Vec<u8>,
    /// Padding or something that is not base64 came: nothing follows.
    ended: bool,
    /// Decoded stderr nobody took yet.
    stderr: Vec<u8>,
}

impl Trailer {
    /// The longest text that can be an exit code.
    const MAX_CODE: usize = 32;

    fn feed(&mut self, mut data: &[u8]) {
        if !self.code_ended {
            let end = data.iter().position(|b| *b == 0x1e);
            let code = &data[..end.unwrap_or(data.len())];
            let room = Self::MAX_CODE.saturating_sub(self.code.len());
            self.code.extend_from_slice(&code[..code.len().min(room)]);
            let Some(end) = end else { return };
            self.code_ended = true;
            data = &data[end + 1..];
        }
        if self.ended || self.code().is_none() {
            return;
        }
        self.group
            .extend(data.iter().filter(|b| !b.is_ascii_whitespace()));
        let rest = self.group.split_off(self.group.len() / 4 * 4);
        let whole = std::mem::replace(&mut self.group, rest);
        self.ended = whole.last() == Some(&b'=');
        match base64::engine::general_purpose::STANDARD.decode(whole) {
            Ok(bytes) => self.stderr.extend(bytes),
            Err(_) => self.ended = true,
        }
    }

    fn code(&self) -> Option<i64> {
        std::str::from_utf8(&self.code).ok()?.trim().parse().ok()
    }
}

impl Deframer {
    fn new(nonce: &str) -> Self {
        let mut marker = vec![0x1e];
        marker.extend_from_slice(marker_name(nonce).as_bytes());
        marker.push(0x1e);
        Self {
            marker,
            held: Vec::new(),
            trailer: None,
        }
    }

    /// Feeds stdout bytes; returns what can be forwarded now.
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if let Some(t) = self.trailer.as_mut() {
            t.feed(data);
            return Vec::new();
        }
        self.held.extend_from_slice(data);
        if let Some(at) = find(&self.held, &self.marker) {
            let after = self.held.split_off(at + self.marker.len());
            self.held.truncate(at);
            self.trailer.insert(Trailer::default()).feed(&after);
            return std::mem::take(&mut self.held);
        }
        // Keep the longest suffix that is a prefix of the marker.
        let keep = (1..self.marker.len())
            .rev()
            .find(|&n| n <= self.held.len() && self.held.ends_with(&self.marker[..n]))
            .unwrap_or(0);
        let rest = self.held.split_off(self.held.len() - keep);
        std::mem::replace(&mut self.held, rest)
    }

    /// The command's stderr that arrived since the last call.
    fn take_stderr(&mut self) -> Vec<u8> {
        self.trailer
            .as_mut()
            .map(|t| std::mem::take(&mut t.stderr))
            .unwrap_or_default()
    }

    /// At EOF: the unforwarded stdout, and the exit code with the stderr
    /// nobody took, when the marker was seen.
    fn finish(self) -> (Vec<u8>, Option<(i64, Vec<u8>)>) {
        let trailer = self.trailer.and_then(|t| Some((t.code()?, t.stderr)));
        (self.held, trailer)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[async_trait]
impl GuestExec for LumeSshExec {
    async fn exec(&self, req: ExecRequest) -> Result<ExecOutput> {
        let (tx, rx) = mpsc::channel(16);
        // Too much output ends the command: its future is dropped.
        let (exit_code, (stdout, stderr)) = tokio::try_join!(
            self.exec_streaming(req, tx),
            collect_output(rx, MAX_COLLECTED_OUTPUT)
        )?;
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    async fn exec_streaming(&self, req: ExecRequest, sink: mpsc::Sender<ExecChunk>) -> Result<i64> {
        if req.stdin.is_some() {
            return Err(VmmError::Unsupported {
                backend: "lume",
                op: "stdin for commands over `lume ssh`",
            });
        }
        let nonce = nonce();
        let argv: Vec<String> = self
            .prefix
            .iter()
            .cloned()
            .chain(self.argv(&req, &nonce))
            .collect();
        let (raw_tx, raw_rx) = mpsc::channel::<ExecChunk>(16);
        // In this task: a caller that gives up drops, and so ends, `lume ssh`.
        let run = crate::exec::run_streaming(&self.program, &argv, None, req.timeout, raw_tx);
        // Owns `raw_rx`: once the caller takes no more output, the command's
        // is discarded instead of blocking it.
        let forward = async {
            let mut raw_rx = raw_rx;
            let mut de = Deframer::new(&nonce);
            while let Some(chunk) = raw_rx.recv().await {
                let (out, err) = match chunk {
                    ExecChunk::Stdout(b) => {
                        let out = de.feed(&b);
                        (out, de.take_stderr())
                    }
                    // lume's own diagnostics (connection failures).
                    ExecChunk::Stderr(b) => (Vec::new(), b),
                };
                for (bytes, wrap) in [
                    (out, ExecChunk::Stdout as fn(Vec<u8>) -> ExecChunk),
                    (err, ExecChunk::Stderr),
                ] {
                    if !bytes.is_empty() && sink.send(wrap(bytes)).await.is_err() {
                        return de;
                    }
                }
            }
            de
        };
        let (code, de) = tokio::join!(run, forward);
        let code = code?;
        let (rest, trailer) = de.finish();
        if !rest.is_empty() {
            let _ = sink.send(ExecChunk::Stdout(rest)).await;
        }
        match trailer {
            Some((rc, stderr)) => {
                if !stderr.is_empty() {
                    let _ = sink.send(ExecChunk::Stderr(stderr)).await;
                }
                Ok(rc)
            }
            // The wrapper never ran (lume could not log in): lume's code.
            None => Ok(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn deframe(chunks: &[&[u8]], nonce: &str) -> (Vec<u8>, Option<(i64, Vec<u8>)>) {
        let mut de = Deframer::new(nonce);
        let mut out = Vec::new();
        for c in chunks {
            out.extend(de.feed(c));
        }
        let (rest, t) = de.finish();
        out.extend(rest);
        (out, t)
    }

    #[test]
    fn deframes_a_marker_split_across_chunks() {
        let (out, t) = deframe(
            &[b"hello\n\x1eCUA-EX", b"EC-n1\x1e3\x1e", b"ZXJy\n", b"\n"],
            "n1",
        );
        assert_eq!(out, b"hello\n");
        assert_eq!(t, Some((3, b"err".to_vec())));
    }

    #[test]
    fn output_without_a_marker_passes_through() {
        let (out, t) = deframe(&[b"Error: VM not found\n"], "n1");
        assert_eq!(out, b"Error: VM not found\n");
        assert_eq!(t, None);
    }

    #[test]
    fn a_marker_prefix_in_output_is_not_swallowed() {
        let (out, t) = deframe(&[b"a\x1eCUA", b"-x\n\x1eCUA-EXEC-n1\x1e0\x1e\n"], "n1");
        assert_eq!(out, b"a\x1eCUA-x\n");
        assert_eq!(t, Some((0, vec![])));
    }

    /// A fake `lume` that runs the command it gets locally, the way
    /// `lume ssh` does: stderr merged into stdout, a trailing newline.
    fn fake_lume(dir: &std::path::Path) -> String {
        let p = dir.join("lume");
        std::fs::write(
            &p,
            "#!/bin/sh\n# lume ssh --timeout 0 <vm> <command>\n\
             [ \"$1\" = ssh ] || exit 64\n\
             [ \"$2\" = --timeout ] || exit 64\n\
             [ \"$4\" = cua-e2e-vm ] || { echo \"Error: VM '$4' not found\"; exit 1; }\n\
             /bin/sh -c \"$5\" 2>&1; rc=$?; echo; exit $rc\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p.display().to_string()
    }

    #[tokio::test]
    async fn separates_stderr_and_keeps_the_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let e = LumeSshExec::new(fake_lume(dir.path()), "cua-e2e-vm");
        let out = e
            .exec(
                ExecRequest::sh("echo out; echo \"it's $X\" >&2; exit 4")
                    .timeout(Duration::from_secs(20))
                    .env_var("X", "set"),
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, 4);
        assert_eq!(out.stdout_str(), "out\n");
        assert_eq!(out.stderr_str(), "it's set\n");
    }

    #[test]
    fn stderr_is_decoded_as_it_arrives() {
        let mut de = Deframer::new("n1");
        assert_eq!(de.feed(b"out\x1eCUA-EXEC-n1\x1e7\x1eZXJ"), b"out");
        assert_eq!(de.take_stderr(), b"");
        assert_eq!(de.feed(b"yb3\nI"), b"");
        assert_eq!(de.take_stderr(), b"err");
        de.feed(b"=\n\n");
        assert_eq!(de.finish(), (vec![], Some((7, b"or".to_vec()))));
    }

    /// A guest that prints without end must not fill the host's memory, on
    /// either stream.
    #[cfg(unix)]
    #[tokio::test]
    async fn collected_output_has_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let e = LumeSshExec::new(fake_lume(dir.path()), "cua-e2e-vm");
        for to in ["", " >&2"] {
            let req = ExecRequest::sh(format!("head -c 70000000 /dev/zero{to}"))
                .timeout(Duration::from_secs(120));
            let err = e.exec(req).await.expect_err("more than the limit");
            assert!(err.to_string().contains("too large"), "{err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_caller_that_gives_up_ends_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let lume = dir.path().join("lume");
        std::fs::write(
            &lume,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&lume, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = LumeSshExec::new(lume.display().to_string(), "vm");
        let exec = e.exec(ExecRequest::sh("true"));
        let pid = async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let pid = tokio::select! {
            r = exec => panic!("ended by itself: {r:?}"),
            pid = pid => pid,
        };
        for _ in 0..250 {
            if !crate::host::pid_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("`lume ssh` outlived its caller");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_nobody_takes_does_not_block_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let e = LumeSshExec::new(fake_lume(dir.path()), "cua-e2e-vm");
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let run = e.exec_streaming(ExecRequest::sh("head -c 20000000 /dev/zero"), tx);
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the command ends")
            .unwrap();
    }

    /// Opens the FIFO for writing without blocking: with no reader yet the
    /// open fails at once with ENXIO instead of waiting for one.
    #[cfg(unix)]
    fn open_fifo_nonblocking(path: &std::path::Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    /// The command cannot finish until the test has seen its first chunk (it
    /// blocks reading a FIFO that only the test writes to), so this fails
    /// only if stdout is held back until the command ends. No timing
    /// assumption: a slow or loaded machine only makes it slower. Nothing
    /// here can block for good: the FIFO is opened without blocking and
    /// retried until the command has opened it, and a command that ends
    /// without ever reading it fails the test at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn streams_stdout_before_the_command_ends() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let made = std::process::Command::new("mkfifo")
            .arg(&go)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo failed");
        let e = LumeSshExec::new(fake_lume(dir.path()), "cua-e2e-vm");
        let (tx, mut rx) = mpsc::channel(16);
        let go_path = go.display().to_string();
        let mut run = tokio::spawn(async move {
            e.exec_streaming(
                ExecRequest::sh("echo first; read _ < \"$GO\"; echo second")
                    .timeout(Duration::from_secs(60))
                    .env_var("GO", go_path),
                tx,
            )
            .await
        });
        let first = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("stdout arrives while the command still runs");
        assert_eq!(first, Some(ExecChunk::Stdout(b"first\n".to_vec())));
        assert!(
            !run.is_finished(),
            "the command ended before it read the FIFO"
        );
        // Release the command once it has the FIFO open for reading.
        let release = async {
            loop {
                match open_fifo_nonblocking(&go) {
                    Ok(mut fifo) => {
                        use std::io::Write;
                        break fifo.write_all(b"go\n").unwrap();
                    }
                    Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                        assert!(
                            !run.is_finished(),
                            "the command ended without reading the FIFO"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => panic!("opening the FIFO: {err}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), release)
            .await
            .expect("the command never opened the FIFO");
        let code = tokio::time::timeout(Duration::from_secs(30), &mut run)
            .await
            .expect("the command did not finish after it was released");
        assert_eq!(code.unwrap().unwrap(), 0);
        assert_eq!(
            rx.recv().await,
            Some(ExecChunk::Stdout(b"second\n".to_vec()))
        );
    }

    #[tokio::test]
    async fn a_missing_vm_reports_lumes_error() {
        let dir = tempfile::tempdir().unwrap();
        let e = LumeSshExec::new(fake_lume(dir.path()), "cua-e2e-gone");
        let out = e
            .exec(ExecRequest::sh("true").timeout(Duration::from_secs(20)))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 1);
        assert!(out.stdout_str().contains("not found"));
    }

    #[tokio::test]
    async fn stdin_is_refused() {
        let e = LumeSshExec::new("lume", "cua-e2e-vm");
        let err = e
            .exec(ExecRequest::sh("cat").stdin(b"x".to_vec()))
            .await
            .unwrap_err();
        assert!(matches!(err, VmmError::Unsupported { .. }));
    }
}
