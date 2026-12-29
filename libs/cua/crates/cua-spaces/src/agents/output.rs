//! What a short host command prints, without waiting for the processes it
//! leaves behind. A login shell's profile may start one (`agent &`) that
//! keeps the shell's output open for as long as it runs: reading to the end
//! would wait for that process, not for the command.

use std::io::Read;
use std::process::{Child, ExitStatus};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// How long after the command ended more of its output may take to arrive.
const LINGER: Duration = Duration::from_millis(500);

/// Reads `from` on a thread of its own, piece by piece.
fn pieces(mut from: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    rx
}

/// All of `rx` until it ends, nothing came for [`LINGER`], or `until`.
fn collect(rx: &Receiver<Vec<u8>>, until: Instant) -> String {
    let mut out = Vec::new();
    while let Ok(b) = rx.recv_timeout(LINGER.min(until.saturating_duration_since(Instant::now()))) {
        out.extend_from_slice(&b);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How `child` ended and what it printed (stdout, then stderr; empty when not
/// piped). One that takes longer than `wait` is stopped: `None`.
pub(super) fn output_within(
    mut child: Child,
    wait: Duration,
) -> Option<(ExitStatus, String, String)> {
    let out = child.stdout.take().map(pieces);
    let err = child.stderr.take().map(pieces);
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < wait => std::thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let until = Instant::now() + 2 * LINGER;
    let text = |rx: Option<Receiver<Vec<u8>>>| rx.map(|r| collect(&r, until)).unwrap_or_default();
    Some((status, text(out), text(err)))
}
