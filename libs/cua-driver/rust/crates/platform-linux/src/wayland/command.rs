// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The png stream and process exit are both part of the capture deadline.
//! Never block on a full pipe or orphan a screenshot process after timeout.

use anyhow::{bail, ensure, Context, Result};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn grim(output: Option<&str>, deadline: Instant) -> Result<Vec<u8>> {
    let mut command = Command::new("grim");
    command.args(["-t", "png", "-l", "0"]);
    if let Some(output) = output {
        command.args(["-o", output]);
    }
    command.arg("-");
    read_command(&mut command, deadline, 256 * 1024 * 1024)
}

fn read_command(command: &mut Command, deadline: Instant, limit: usize) -> Result<Vec<u8>> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .context("capture_timeout: screenshot helper deadline expired")
    };
    remaining()?;
    let (mut reader, writer) = UnixStream::pair()?;
    command
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null());
    let mut child = command.spawn().context("unable to run screenshot helper")?;
    // Command retains a copy of the writer. Close it so EOF means child EOF.
    command.stdout(Stdio::null());
    let result = (|| {
        let mut out = Vec::new();
        let mut chunk = [0; 16384];
        loop {
            reader.set_read_timeout(Some(remaining()?))?;
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    ensure!(
                        out.len().saturating_add(count) <= limit,
                        "screenshot helper output too large"
                    );
                    out.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    bail!("capture_timeout: screenshot helper stalled")
                }
                Err(error) => return Err(error.into()),
            }
        }
        loop {
            let wait = remaining()?;
            if let Some(status) = child.try_wait()? {
                ensure!(
                    status.success() && !out.is_empty(),
                    "screenshot helper failed ({status}) or returned no pixels"
                );
                return Ok(out);
            }
            std::thread::sleep(wait.min(Duration::from_millis(4)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn helper_stream_is_bounded_and_a_stalled_child_is_reaped() {
        let deadline = || Instant::now() + Duration::from_secs(1);
        let command = || {
            let mut cmd = Command::new("printf");
            cmd.arg("pixels");
            cmd
        };
        assert_eq!(
            read_command(&mut command(), deadline(), 6).unwrap(),
            b"pixels"
        );
        assert!(read_command(&mut command(), deadline(), 5).is_err());
        let start = Instant::now();
        let error = read_command(
            Command::new("sleep").arg("20"),
            start + Duration::from_millis(60),
            16,
        )
        .unwrap_err();
        assert!(error.to_string().contains("capture_timeout"));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(read_command(&mut command(), start, 6).is_err());
    }
}
