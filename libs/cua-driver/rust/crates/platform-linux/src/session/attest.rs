// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::proc_fs;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const PROBE: Duration = Duration::from_millis(700);

impl ProcessInstance {
    pub(crate) fn read(pid: u32) -> Option<Self> {
        let proc = proc_fs::read_process_stat(pid).ok()??;
        (!matches!(proc.state, 'X' | 'Z')).then_some(Self {
            pid,
            start_time: proc.start_time,
        })
    }

    pub(crate) fn alive(self) -> bool {
        Self::read(self.pid) == Some(self)
    }
}

pub(super) fn instance(fd: RawFd) -> Option<ProcessInstance> {
    ProcessInstance::read(proc_fs::peer_pid(fd).ok()?.try_into().ok()?)
}

pub(super) fn connect(path: &Path, timeout: Duration) -> Option<UnixStream> {
    if !path.is_absolute() || timeout.is_zero() {
        return None;
    }
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).ok()?;
    socket
        .connect_timeout(&socket2::SockAddr::unix(path).ok()?, timeout)
        .ok()?;
    Some(socket.into())
}

fn bus_owner(compositor: Compositor, deadline: Instant) -> Option<ProcessInstance> {
    let name = match compositor {
        Compositor::Mutter => "org.gnome.Shell",
        Compositor::KWin => "org.kde.KWin",
        _ => return None,
    };
    // This also runs inside Tokio tools. Own the bus executor, and ask
    // GetNameOwner only, which cannot auto-start a compositor or a helper.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async {
            tokio::time::timeout_at(deadline.into(), async {
                let conn = zbus::Connection::session().await.ok()?;
                let bus = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
                let owner = bus.get_name_owner(name.try_into().ok()?).await.ok()?;
                let uid = bus
                    .get_connection_unix_user(owner.clone().into())
                    .await
                    .ok()?;
                // SAFETY: getuid takes no arguments and has no side effects.
                if uid != unsafe { libc::getuid() } {
                    return None;
                }
                let pid = bus
                    .get_connection_unix_process_id(owner.into())
                    .await
                    .ok()?;
                ProcessInstance::read(pid)
            })
            .await
            .ok()
            .flatten()
        })
    })
    .join()
    .ok()
    .flatten()
}

fn wrapper_matches(
    peer: ProcessInstance,
    owner: ProcessInstance,
    parent: Option<u32>,
    system_wrapper: bool,
    system_kwin: bool,
) -> bool {
    system_wrapper && system_kwin && parent == Some(peer.pid) && peer.start_time <= owner.start_time
}

fn kwin_wrapper(peer: ProcessInstance, owner: ProcessInstance) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", owner.pid)).unwrap_or_default();
    let parent = stat
        .rsplit_once(')')
        .and_then(|(_, s)| s.split_whitespace().nth(1)?.parse().ok());
    let wrapper = proc_fs::running_executable(peer.pid).is_some_and(|exe| {
        exe.is_system_program(&["kwin_wayland_wrapper", ".kwin_wayland_wrapper-wrapped"])
    });
    let kwin = proc_fs::running_executable(owner.pid)
        .is_some_and(|exe| exe.is_system_program(&["kwin_wayland", ".kwin_wayland-wrapped"]));
    wrapper_matches(peer, owner, parent, wrapper, kwin) && peer.alive() && owner.alive()
}

fn classify(
    display: Option<ProcessInstance>,
    claims: &[(Compositor, Option<ProcessInstance>, Proof)],
) -> (Compositor, Attestation) {
    let unproven = |reason| {
        (
            Compositor::Generic,
            Attestation::Unproven {
                claimed: claims.first().map(|c| c.0),
                reason,
            },
        )
    };
    let Some(display) = display else {
        return unproven("display_peer_unavailable");
    };
    let mut matches = claims.iter().filter_map(|&(kind, owner, by)| {
        let peer = owner?;
        (peer == display || by == Proof::KWinWrapper)
            .then_some((kind, Attestation::Proven { peer, by }))
    });
    match (matches.next(), matches.next()) {
        (Some(one), None) => one,
        (Some(_), Some(_)) => unproven("conflicting_compositor_claims"),
        _ if claims.is_empty() => (Compositor::Generic, Attestation::Unclaimed),
        _ => unproven("compositor_peer_mismatch"),
    }
}

pub(super) fn detect(session: &mut LinuxSession) {
    let endpoints = &session.endpoints;
    let deadline = Instant::now() + PROBE;
    let display = endpoints
        .wayland_path()
        .filter(|_| std::env::var_os("WAYLAND_SOCKET").is_none())
        .and_then(|path| connect(&path, PROBE));
    let peer = display.as_ref().and_then(|s| instance(s.as_raw_fd()));
    let mut claims = Vec::new();
    for (kind, key) in [
        (Compositor::Hyprland, "HYPRLAND_INSTANCE_SIGNATURE"),
        (Compositor::Sway, "SWAYSOCK"),
        (Compositor::Niri, "NIRI_SOCKET"),
        (Compositor::Umbriel, "UMBRIEL_SOCKET"),
        (Compositor::Injected, "CUA_INJECT_SOCKET"),
    ] {
        if !endpoints.0.contains_key(key) {
            continue;
        }
        let path = if kind == Compositor::Hyprland {
            endpoints.hyprland_dir().map(|dir| dir.join(".socket.sock"))
        } else {
            endpoints.path(key)
        };
        let owner = path
            .and_then(|p| connect(&p, deadline.saturating_duration_since(Instant::now())))
            .and_then(|sock| instance(sock.as_raw_fd()));
        claims.push((kind, owner, Proof::Ipc));
    }
    if let (Some(socket), Some(peer)) = (display, peer) {
        if let Ok(conn) = wayland_client::Connection::from_socket(socket) {
            match crate::wayland::logical_layout::identify(&conn, deadline) {
                Ok(Some(kind)) => {
                    let owner = bus_owner(kind, deadline);
                    let by = if kind == Compositor::KWin
                        && owner.is_some_and(|o| o != peer && kwin_wrapper(peer, o))
                    {
                        Proof::KWinWrapper
                    } else {
                        Proof::BusOwner
                    };
                    claims.push((kind, owner, by));
                }
                Ok(None) => {}
                Err(_) if claims.is_empty() => {
                    session.display_peer = Some(peer);
                    session.attestation = Attestation::Unproven {
                        claimed: None,
                        reason: "display_probe_failed",
                    };
                    return;
                }
                Err(_) => {}
            }
        }
    }
    session.display_peer = peer;
    let (kind, proof) = classify(peer, &claims);
    session.compositor = Some(kind);
    session.attestation = proof;
}

#[cfg(test)]
mod tests {
    use super::*;
    use Compositor::*;

    fn process(pid: u32) -> ProcessInstance {
        ProcessInstance {
            pid,
            start_time: u64::from(pid),
        }
    }

    #[test]
    fn a_wrapper_must_be_the_verified_parent_of_the_verified_bus_owner() {
        let peer = process(10);
        let owner = process(12);
        assert!(wrapper_matches(peer, owner, Some(10), true, true));
        for (parent, wrapper, kwin) in [
            (None, true, true),
            (Some(11), true, true),
            (Some(10), false, true),
            (Some(10), true, false),
        ] {
            assert!(!wrapper_matches(peer, owner, parent, wrapper, kwin));
        }
        assert!(!wrapper_matches(owner, peer, Some(12), true, true));
    }

    #[test]
    fn stale_inherited_conflicting_and_missing_peers_are_distinct() {
        let peer = Some(process(7));
        let other = Some(process(8));
        assert_eq!(classify(peer, &[]), (Generic, Attestation::Unclaimed));
        for kind in [Hyprland, Sway, Niri, Umbriel, Injected, Mutter, KWin] {
            let by = if matches!(kind, Mutter | KWin) {
                Proof::BusOwner
            } else {
                Proof::Ipc
            };
            assert_eq!(classify(peer, &[(kind, peer, by)]).0, kind);
            for stale in [
                None,
                other,
                Some(ProcessInstance {
                    pid: 7,
                    start_time: 1,
                }),
            ] {
                assert!(matches!(
                    classify(peer, &[(kind, stale, by)]).1,
                    Attestation::Unproven { .. }
                ));
            }
        }
        assert_eq!(
            classify(
                peer,
                &[(Hyprland, other, Proof::Ipc), (Niri, peer, Proof::Ipc)]
            )
            .0,
            Niri
        );
        assert!(matches!(
            classify(peer, &[(Sway, peer, Proof::Ipc), (Niri, peer, Proof::Ipc)]).1,
            Attestation::Unproven {
                reason: "conflicting_compositor_claims",
                ..
            }
        ));
        assert!(matches!(
            classify(None, &[]).1,
            Attestation::Unproven { .. }
        ));
    }

    #[test]
    fn a_real_socket_peer_is_pinned_to_its_process_instance() {
        let (client, _server) = UnixStream::pair().unwrap();
        let proc = instance(client.as_raw_fd()).unwrap();
        assert_eq!(proc.pid, std::process::id());
        assert!(proc.alive());
        assert!(!ProcessInstance {
            start_time: 0,
            ..proc
        }
        .alive());
    }
}
