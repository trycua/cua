//! Runs a command and streams its output as [`ExecFrame`]s.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::ExecFrame;
use crate::children::{Children, deadline, exit_code};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The exit code of a command killed at its timeout.
const TIMED_OUT: i64 = 124;

/// How long the last output of a command is still read past its timeout.
const DRAIN: Duration = Duration::from_millis(500);

/// Where frames go; `None` once the last one was sent.
type Out<W> = Arc<Mutex<Option<W>>>;

fn send<W: Write>(out: &Out<W>, frame: &ExecFrame) {
    let mut line = serde_json::to_vec(frame).unwrap_or_default();
    line.push(b'\n');
    if let Some(w) = out.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = w.write_all(&line);
    }
}

/// Sends the last frame and closes the stream.
fn finish<W: Write>(out: &Out<W>, frame: &ExecFrame) {
    send(out, frame);
    out.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// Copies `pipe` to frames until its end, and past the stream's: a server the
/// command left running must not die of a closed pipe when it logs. `_open`
/// is dropped at the end, which is how it is noticed.
fn pump<W: Write>(
    mut pipe: impl Read,
    frame: fn(String) -> ExecFrame,
    out: &Out<W>,
    _open: Sender<()>,
) {
    let mut buf = vec![0u8; 32 * 1024];
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            return;
        }
        send(out, &frame(B64.encode(&buf[..n])));
    }
}

/// Waits until every pump is done (nothing is ever sent, the channel closes),
/// or `until`.
fn drained(open: &Receiver<()>, until: Option<Instant>) {
    let _ = match until {
        None => open.recv().ok(),
        Some(d) => {
            let left = d.saturating_duration_since(Instant::now()).max(DRAIN);
            open.recv_timeout(left).ok()
        }
    };
}

/// Runs `cmd` with `stdin` and streams its output to `to`, ending with
/// [`ExecFrame::Exit`] (124 when it was killed at `timeout`) or
/// [`ExecFrame::Error`]. The output ends when every process holding it is
/// done, as with a shell pipeline; with a `timeout`, no later than that, even
/// when the command left something running in another session.
pub fn run<W: Write + Send + 'static>(
    children: &Children,
    cmd: &mut Command,
    stdin: Option<Vec<u8>>,
    timeout: Option<Duration>,
    to: W,
) {
    let out: Out<W> = Arc::new(Mutex::new(Some(to)));
    let program = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = match children.spawn(cmd, |_| {}) {
        Ok(c) => c,
        Err(e) => return finish(&out, &ExecFrame::Error(format!("{program}: {e}"))),
    };
    let pid = child.pid;
    let until = timeout.and_then(deadline);
    let (open, closed) = channel();
    let threads = || -> std::io::Result<()> {
        let thread = std::thread::Builder::new;
        if let (Some(data), Some(mut to)) = (stdin, child.stdin.take()) {
            thread().spawn(move || {
                let _ = to.write_all(&data);
            })?;
        }
        if let Some(pipe) = child.stdout.take() {
            let (out, open) = (out.clone(), open.clone());
            thread().spawn(move || pump(pipe, ExecFrame::Stdout, &out, open))?;
        }
        if let Some(pipe) = child.stderr.take() {
            let (out, open) = (out.clone(), open.clone());
            thread().spawn(move || pump(pipe, ExecFrame::Stderr, &out, open))?;
        }
        Ok(())
    };
    let kill = || {
        children.signal(pid, libc::SIGKILL);
        children.wait(pid, deadline(Duration::from_secs(5)));
        children.forget(pid);
    };
    if let Err(e) = threads() {
        kill();
        return finish(&out, &ExecFrame::Error(format!("{program}: {e}")));
    }
    drop(open);
    let code = match children.wait(pid, until) {
        Some(status) => exit_code(status),
        None => {
            kill();
            TIMED_OUT
        }
    };
    drained(&closed, until);
    finish(&out, &ExecFrame::Exit(code));
}
