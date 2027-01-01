// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reads the session's screen-lock state from the owned D-Bus screensavers
//! and `logind`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::screen_lock::{
    candidate_services, classify_lock, classify_owner_lookup_error, classify_service_error,
    env_var_from_environ, owner_matches_caller, select_logind_locked, CallerIdentity,
    LogindSession, OwnerIdentity, OwnerMatch, ScreenSaverService, ServiceProbe, SessionBusStatus,
};
use cua_driver_core::screen_lock::LockState;

const LOCK_PROBE_CAP: Duration = Duration::from_millis(500);

enum SessionBusTarget {
    /// Use `zbus::Connection::session()` (`DBUS_SESSION_BUS_ADDRESS` or
    /// `XDG_RUNTIME_DIR/bus`).
    Ambient,
    /// Connect to a discovered address without mutating the process env.
    Discovered(String),
    None,
}

/// Probe the session's screen-lock state across all owned desktop screensaver
/// services (`org.gnome.ScreenSaver`, `org.freedesktop.ScreenSaver`,
/// `org.cinnamon.ScreenSaver`, `org.mate.ScreenSaver`, `org.xfce.ScreenSaver`)
/// and `systemd-logind`'s `LockedHint` fallback.
///
/// The probe tolerates stripped desktop variables (e.g. `XDG_CURRENT_DESKTOP`
/// unset), `systemd --user` services where `GetSessionByPID` returns no
/// session, and out-of-session callers targeting the same `DISPLAY`, while
/// isolating headless `Xvfb` / container displays from unrelated sessions.
/// Returns [`LockState::Unavailable`] when no lock source applies (headless
/// `Xvfb`, containers without a screensaver or `logind`, or compositors that
/// expose no lock state), and [`LockState::Unknown`] when an owned matching
/// screensaver or live probe fails or times out.
pub fn locked() -> LockState {
    use crate::desktop::{Compositor, Desktop};
    let desktop = crate::desktop::desktop().attested();
    if matches!(
        desktop,
        Desktop::Wayland(Compositor::Injected | Compositor::Hyprland | Compositor::Niri)
    ) || std::env::var_os("SWAYSOCK").is_some()
    {
        return LockState::Unavailable("this compositor reports no lock state".into());
    }

    let xdg_current = env_var_nonempty("XDG_CURRENT_DESKTOP");
    let xdg_session = env_var_nonempty("XDG_SESSION_DESKTOP");
    let desktop_session = env_var_nonempty("DESKTOP_SESSION");
    let candidates = candidate_services(&[
        xdg_current.as_deref(),
        xdg_session.as_deref(),
        desktop_session.as_deref(),
    ]);

    let display = env_var_nonempty("DISPLAY");
    let wayland_display = env_var_nonempty("WAYLAND_DISPLAY");
    let has_display = display.is_some() || wayland_display.is_some();
    let caller = CallerIdentity {
        uid: crate::session_bus::current_uid(),
        logind_session: None,
        display,
        wayland_display,
        xdg_session_id: env_var_nonempty("XDG_SESSION_ID"),
        is_x11: desktop == Desktop::X11,
    };

    let target = resolve_session_bus_target(has_display);
    let has_system_bus = system_bus_might_exist();
    if matches!(target, SessionBusTarget::None) && !has_system_bus {
        return LockState::Unavailable("no D-Bus session or system bus is available".into());
    }

    let deadline = cua_driver_core::desktop_state::foreground::operation_deadline(LOCK_PROBE_CAP);
    let wait = deadline.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        return LockState::Unknown("lock probe deadline elapsed".into());
    }
    crate::session_bus::run(async {
        tokio::time::timeout_at(deadline.into(), probe_lock(target, caller, candidates))
            .await
            .map_err(|_| anyhow::anyhow!("screen-lock probe did not answer within {wait:?}"))
    })
    .unwrap_or_else(|error| LockState::Unknown(error.to_string()))
}

fn env_var_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn resolve_session_bus_target(has_display: bool) -> SessionBusTarget {
    if let Some(raw) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        return if raw.is_empty() {
            SessionBusTarget::None
        } else {
            SessionBusTarget::Ambient
        };
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if Path::new(&runtime_dir).join("bus").exists() {
            return SessionBusTarget::Ambient;
        }
    }
    if has_display {
        if let Some(address) = crate::session_bus::discover_session_bus_address() {
            return SessionBusTarget::Discovered(address);
        }
    }
    SessionBusTarget::None
}

fn system_bus_might_exist() -> bool {
    match std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS") {
        Some(value) => !value.is_empty(),
        None => Path::new("/run/dbus/system_bus_socket").exists(),
    }
}

async fn connect_address(address: &str) -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::address(address)?.build().await
}

async fn probe_lock(
    target: SessionBusTarget,
    mut caller: CallerIdentity,
    candidates: Vec<ScreenSaverService>,
) -> LockState {
    // Neither source alone can establish an unlocked session. Query them
    // concurrently without caching the answer. A positive report wins even
    // if the other bus is stalled until after the caller's deadline.
    let saver = probe_savers(target, caller.clone(), candidates);
    let logind = async {
        let hint = LogindCache::default().locked_hint(&mut caller).await;
        if hint == Some(true) {
            return Err(classify_lock(&[], hint, &SessionBusStatus::Connected));
        }
        Ok(hint)
    };
    match tokio::try_join!(saver, logind) {
        Ok(((probes, status), hint)) => classify_lock(&probes, hint, &status),
        Err(locked) => locked,
    }
}

async fn probe_savers(
    target: SessionBusTarget,
    mut caller: CallerIdentity,
    candidates: Vec<ScreenSaverService>,
) -> Result<(Vec<(&'static str, ServiceProbe)>, SessionBusStatus), LockState> {
    let (session_opt, mut bus_status) = match target {
        SessionBusTarget::None => (
            None,
            SessionBusStatus::Absent("no D-Bus session bus address is available".into()),
        ),
        SessionBusTarget::Ambient => match zbus::Connection::session().await {
            Ok(conn) => (Some(conn), SessionBusStatus::Connected),
            Err(error) => (
                None,
                SessionBusStatus::Absent(format!("session bus unavailable: {error}")),
            ),
        },
        SessionBusTarget::Discovered(address) => match connect_address(&address).await {
            Ok(conn) => (Some(conn), SessionBusStatus::Connected),
            Err(error) => (
                None,
                SessionBusStatus::Absent(format!("session bus unavailable: {error}")),
            ),
        },
    };

    let mut logind = LogindCache::default();
    let mut probes: Vec<(&str, ServiceProbe)> = Vec::new();

    if let Some(session) = session_opt {
        match list_names(&session).await {
            Ok(names) => {
                let owned: HashSet<String> = names.into_iter().collect();
                for candidate in &candidates {
                    if !owned.contains(candidate.service) {
                        continue;
                    }
                    let probe = probe_service(&session, &mut logind, &mut caller, *candidate).await;
                    let locked_now = matches!(probe, ServiceProbe::Active(true));
                    probes.push((candidate.service, probe));
                    if locked_now {
                        return Err(classify_lock(&probes, None, &bus_status));
                    }
                }
            }
            Err(error) => {
                bus_status =
                    SessionBusStatus::Failed(format!("org.freedesktop.DBus.ListNames: {error}"));
            }
        }
    }

    Ok((probes, bus_status))
}

async fn probe_service(
    session: &zbus::Connection,
    logind: &mut LogindCache,
    caller: &mut CallerIdentity,
    candidate: ScreenSaverService,
) -> ServiceProbe {
    let owner =
        match dbus_daemon_call::<_, String>(session, "GetNameOwner", &(candidate.service,)).await {
            Ok(owner) => owner,
            Err(error) => return classify_owner_error(&error),
        };
    let owner_uid = match dbus_daemon_call::<_, u32>(
        session,
        "GetConnectionUnixUser",
        &(owner.as_str(),),
    )
    .await
    {
        Ok(uid) => uid,
        Err(error) => return classify_owner_error(&error),
    };
    let owner_pid =
        match dbus_daemon_call::<_, u32>(session, "GetConnectionUnixProcessID", &(owner.as_str(),))
            .await
        {
            Ok(pid) => pid,
            Err(error) => return classify_owner_error(&error),
        };

    let same_process = owner_pid == std::process::id();
    if !same_process {
        let (proc_display, proc_wayland, proc_session_type) = read_process_display_env(owner_pid);
        let mut identity = OwnerIdentity {
            uid: Some(owner_uid),
            logind_session: None,
            display: proc_display,
            wayland_display: proc_wayland,
            session_type: proc_session_type,
        };
        let pure_wayland_owner = caller.is_x11
            && identity.display.is_none()
            && (identity.wayland_display.is_some()
                || identity
                    .session_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("wayland")));
        let needs_logind = owner_uid == caller.uid
            && !caller.has_definite_x11_display_decision(identity.display.as_deref())
            && !pure_wayland_owner;
        if needs_logind {
            logind
                .populate_sessions(caller, owner_pid, &mut identity)
                .await;
        }
        if owner_matches_caller(caller, &identity) != OwnerMatch::Match {
            return ServiceProbe::OtherSession;
        }
    }

    query_get_active(session, &owner, candidate).await
}

fn read_process_display_env(pid: u32) -> (Option<String>, Option<String>, Option<String>) {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return (None, None, None);
    };
    (
        env_var_from_environ(&raw, b"DISPLAY"),
        env_var_from_environ(&raw, b"WAYLAND_DISPLAY"),
        env_var_from_environ(&raw, b"XDG_SESSION_TYPE"),
    )
}

async fn dbus_daemon_call<B, R>(
    session: &zbus::Connection,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: serde::de::DeserializeOwned + zbus::zvariant::Type,
{
    let reply = session
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            method,
            body,
        )
        .await?;
    reply.body().deserialize()
}

async fn list_names(session: &zbus::Connection) -> zbus::Result<Vec<String>> {
    dbus_daemon_call(session, "ListNames", &()).await
}

async fn query_get_active(
    session: &zbus::Connection,
    owner: &str,
    candidate: ScreenSaverService,
) -> ServiceProbe {
    let reply = match session
        .call_method(
            Some(owner),
            candidate.path,
            Some(candidate.service),
            "GetActive",
            &(),
        )
        .await
    {
        Ok(reply) => reply,
        Err(error) => return classify_dbus_error(&error),
    };
    match reply.body().deserialize::<bool>() {
        Ok(active) => ServiceProbe::Active(active),
        Err(error) => ServiceProbe::Failed(format!("invalid GetActive reply: {error}")),
    }
}

fn dbus_error_name(error: &zbus::Error) -> Option<String> {
    match error {
        zbus::Error::MethodError(name, _, _) => Some(name.to_string()),
        zbus::Error::FDO(error) => Some(zbus::DBusError::name(&**error).to_string()),
        _ => None,
    }
}

fn classify_owner_error(error: &zbus::Error) -> ServiceProbe {
    classify_owner_lookup_error(dbus_error_name(error).as_deref(), format!("{error:#}"))
}

fn classify_dbus_error(error: &zbus::Error) -> ServiceProbe {
    classify_service_error(dbus_error_name(error).as_deref(), format!("{error:#}"))
}

#[derive(Default)]
struct LogindCache {
    system_attempted: bool,
    system: Option<zbus::Connection>,
    caller_session_loaded: bool,
    sessions_loaded: bool,
    sessions: Vec<LogindSession>,
}

impl LogindCache {
    async fn ensure_system(&mut self) -> Option<zbus::Connection> {
        if !self.system_attempted {
            self.system_attempted = true;
            if system_bus_might_exist() {
                self.system = zbus::Connection::system().await.ok();
            }
        }
        self.system.clone()
    }

    async fn ensure_caller_session(
        &mut self,
        system: &zbus::Connection,
        caller: &mut CallerIdentity,
    ) {
        if !self.caller_session_loaded {
            self.caller_session_loaded = true;
            caller.logind_session = get_session_by_pid(system, std::process::id()).await;
        }
    }

    async fn ensure_sessions(&mut self, system: &zbus::Connection, uid: u32) {
        if !self.sessions_loaded {
            self.sessions_loaded = true;
            self.sessions = list_user_logind_sessions(system, uid).await;
        }
    }

    async fn populate_sessions(
        &mut self,
        caller: &mut CallerIdentity,
        owner_pid: u32,
        owner: &mut OwnerIdentity,
    ) {
        let Some(system) = self.ensure_system().await else {
            return;
        };
        self.ensure_caller_session(&system, caller).await;
        owner.logind_session = get_session_by_pid(&system, owner_pid).await;
        if let Some(owner_path) = owner.logind_session.as_deref() {
            if owner.display.is_none() || owner.session_type.is_none() {
                self.ensure_sessions(&system, caller.uid).await;
                if let Some(session) = self.sessions.iter().find(|s| s.path == owner_path) {
                    if owner.display.is_none() {
                        owner.display = session.display.clone();
                    }
                    if owner.session_type.is_none() && !session.session_type.is_empty() {
                        owner.session_type = Some(session.session_type.clone());
                    }
                }
            }
        }
    }

    async fn locked_hint(&mut self, caller: &mut CallerIdentity) -> Option<bool> {
        let system = self.ensure_system().await?;
        let (path, sessions) = tokio::join!(
            get_session_by_pid(&system, std::process::id()),
            list_user_logind_sessions(&system, caller.uid)
        );
        caller.logind_session = path;
        select_logind_locked(caller, &sessions)
    }
}

async fn get_session_by_pid(system: &zbus::Connection, pid: u32) -> Option<String> {
    let reply = system
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(pid,),
        )
        .await
        .ok()?;
    let path: OwnedObjectPath = reply.body().deserialize().ok()?;
    Some(path.as_str().to_owned())
}

async fn list_user_logind_sessions(system: &zbus::Connection, uid: u32) -> Vec<LogindSession> {
    let reply = match system
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "ListSessions",
            &(),
        )
        .await
    {
        Ok(reply) => reply,
        Err(_) => return Vec::new(),
    };
    let raw: Vec<(String, u32, String, String, OwnedObjectPath)> = match reply.body().deserialize()
    {
        Ok(sessions) => sessions,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for (id, session_uid, _user, _seat, path) in raw {
        if session_uid != uid {
            continue;
        }
        let path_str = path.as_str().to_owned();
        let props_reply = match system
            .call_method(
                Some("org.freedesktop.login1"),
                path_str.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.login1.Session",),
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => continue,
        };
        let props: HashMap<String, OwnedValue> = match props_reply.body().deserialize() {
            Ok(props) => props,
            Err(_) => continue,
        };
        let display = props
            .get("Display")
            .and_then(|value| <&str>::try_from(value).ok())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
        let session_type = props
            .get("Type")
            .and_then(|value| <&str>::try_from(value).ok())
            .unwrap_or_default()
            .to_owned();
        let state = props
            .get("State")
            .and_then(|value| <&str>::try_from(value).ok())
            .unwrap_or_default()
            .to_owned();
        let locked_hint = props
            .get("LockedHint")
            .and_then(|value| bool::try_from(value).ok());
        out.push(LogindSession {
            id,
            path: path_str,
            uid: session_uid,
            display,
            session_type,
            state,
            locked_hint,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method_error(name: &str, detail: &str) -> zbus::Error {
        let call = zbus::message::Message::method_call("/org/freedesktop/ScreenSaver", "GetActive")
            .expect("method call builder")
            .destination("org.freedesktop.ScreenSaver")
            .expect("destination")
            .interface("org.freedesktop.ScreenSaver")
            .expect("interface")
            .build(&())
            .expect("method call message");
        let reply = zbus::message::Message::error(&call.header(), name)
            .expect("error builder")
            .build(&(detail,))
            .expect("error message");
        zbus::Error::from(reply)
    }

    #[test]
    fn classify_dbus_and_owner_errors_handle_not_supported_and_fdo() {
        let method_not_supported = method_error(
            "org.freedesktop.DBus.Error.NotSupported",
            "This method is not part of the idle inhibition specification",
        );
        assert_eq!(
            classify_dbus_error(&method_not_supported),
            ServiceProbe::Unsupported
        );
        assert!(matches!(
            classify_owner_error(&method_not_supported),
            ServiceProbe::Failed(_)
        ));

        let fdo_not_supported =
            zbus::Error::FDO(Box::new(zbus::fdo::Error::NotSupported("no".into())));
        assert_eq!(
            classify_dbus_error(&fdo_not_supported),
            ServiceProbe::Unsupported
        );
        assert!(matches!(
            classify_owner_error(&fdo_not_supported),
            ServiceProbe::Failed(_)
        ));

        let vanished = zbus::Error::FDO(Box::new(zbus::fdo::Error::NameHasNoOwner("gone".into())));
        assert_eq!(classify_dbus_error(&vanished), ServiceProbe::Unsupported);
        assert_eq!(classify_owner_error(&vanished), ServiceProbe::Unsupported);

        let denied = zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied("denied".into())));
        assert!(matches!(
            classify_dbus_error(&denied),
            ServiceProbe::Failed(_)
        ));
        assert!(matches!(
            classify_owner_error(&denied),
            ServiceProbe::Failed(_)
        ));
    }
}
