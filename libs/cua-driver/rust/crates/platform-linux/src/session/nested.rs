// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A registry requesting isolation owns its compositor. Only the child's
//! actual socket can make the session ready. Never fall back to the host.

use super::{attest, ProcessInstance, ENABLE_WAYLAND_ENV};
use anyhow::{bail, Context, Result};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const HOST: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "NIRI_SOCKET",
    "SWAYSOCK",
    "UMBRIEL_SOCKET",
    "CUA_INJECT_SOCKET",
    "LIBEI_SOCKET",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "DESKTOP_SESSION",
    "KDE_FULL_SESSION",
];

pub(crate) struct NestedSession {
    peer: ProcessInstance,
    socket: PathBuf,
    stop: mpsc::Sender<()>,
    owner: Option<std::thread::JoinHandle<()>>,
}

impl Drop for NestedSession {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.owner.take() {
            let _ = handle.join();
        }
        if let Some(dir) = self.socket.parent() {
            let marker = dir.join(".cua-nested-display");
            if std::fs::read_to_string(&marker)
                .is_ok_and(|s| self.socket.file_name() == Some(s.as_ref()))
            {
                let _ = std::fs::remove_file(marker);
            }
        }
    }
}

impl NestedSession {
    pub(crate) fn check(&self) -> Result<()> {
        if !self.peer.alive()
            || attest::connect(&self.socket, Duration::from_millis(150))
                .and_then(|s| attest::instance(s.as_raw_fd()))
                != Some(self.peer)
        {
            bail!("nested compositor lost");
        }
        Ok(())
    }
}

fn socket_of_child(
    dir: &Path,
    child: &mut Child,
    deadline: Instant,
) -> Result<(ProcessInstance, PathBuf)> {
    let peer = ProcessInstance::read(child.id()).context("nested compositor exited at launch")?;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!("nested compositor exited: {status}");
        }
        for entry in std::fs::read_dir(dir)?.flatten() {
            let name = entry.file_name();
            if !name
                .to_str()
                .and_then(|s| s.strip_prefix("wayland-"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            let timeout =
                Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now()));
            if attest::connect(&entry.path(), timeout).and_then(|s| attest::instance(s.as_raw_fd()))
                == Some(peer)
            {
                return Ok((peer, entry.path()));
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    bail!("timed out waiting for the nested compositor's socket")
}

fn launch(dir: PathBuf, mut command: Command, timeout: Duration) -> Result<NestedSession> {
    let (started, ready) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let owner = std::thread::Builder::new()
        .name("cua-nested-compositor".into())
        .spawn(move || {
            // Linux associates PDEATHSIG with the spawning *thread*. This owner
            // stays alive until the last registry drops or the compositor exits.
            let parent = std::process::id();
            // SAFETY: both syscalls are async-signal-safe, without allocation.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let _ = started.send(Err(e).context("nested compositor spawn failed"));
                    return;
                }
            };
            let outcome = socket_of_child(&dir, &mut child, Instant::now() + timeout);
            let ok = outcome.is_ok();
            if started.send(outcome).is_ok() && ok {
                while matches!(
                    stopped.recv_timeout(Duration::from_millis(250)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        })?;
    match ready.recv()? {
        Ok((peer, socket)) => Ok(NestedSession {
            peer,
            socket,
            stop,
            owner: Some(owner),
        }),
        Err(e) => {
            let _ = owner.join();
            Err(e)
        }
    }
}

static ACTIVE: Mutex<Weak<NestedSession>> = Mutex::new(Weak::new());

pub(crate) fn acquire() -> Result<Option<Arc<NestedSession>>> {
    if std::env::var_os("CUA_WAYLAND_NEST").is_none() {
        return Ok(None);
    }
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(nested) = active.upgrade() {
        nested.check()?;
        return Ok(Some(nested));
    }
    let mut command = Command::new(
        std::env::var_os("CUA_WAYLAND_NEST_COMPOSITOR").unwrap_or_else(|| "labwc".into()),
    );
    for key in HOST {
        command.env_remove(key);
        std::env::remove_var(key);
    }
    command
        .env("WLR_BACKENDS", "headless")
        .env("WLR_RENDERER", "pixman")
        .env("WLR_RENDERER_ALLOW_SOFTWARE", "1")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .env("WLR_HEADLESS_OUTPUTS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Keep even consumers that run before the registry guard off the host.
    std::env::set_var("WAYLAND_DISPLAY", "/dev/null");
    std::env::set_var(ENABLE_WAYLAND_ENV, "1");
    let result = (|| -> Result<_> {
        let dir = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR for nesting")?,
        );
        anyhow::ensure!(dir.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
        let nested = Arc::new(launch(dir.clone(), command, Duration::from_secs(15))?);
        let name = nested.socket.file_name().unwrap();
        std::env::set_var("WAYLAND_DISPLAY", name);
        let marker = dir.join(".cua-nested-display");
        if !marker.is_symlink() {
            let _ = std::fs::write(marker, name.as_encoded_bytes());
        }
        *active = Arc::downgrade(&nested);
        Ok(Some(nested))
    })();
    crate::runtime::reclassify();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_start_and_unrelated_socket_never_select_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let listener =
            std::os::unix::net::UnixListener::bind(dir.path().join("wayland-7")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let timeout = Duration::from_millis(100);
        assert!(launch(
            dir.path().to_owned(),
            Command::new(dir.path().join("absent")),
            timeout
        )
        .is_err());
        let mut command = Command::new("sleep");
        command.arg("10");
        assert!(launch(dir.path().to_owned(), command, timeout)
            .err()
            .unwrap()
            .to_string()
            .contains("timed out"));
        assert!(listener.accept().is_ok());
    }
}
