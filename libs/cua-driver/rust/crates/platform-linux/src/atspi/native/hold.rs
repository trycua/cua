// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Apps still running an action that was sent to them.

use super::*;

/// GTK 3's ATK bridge answers `doAction` and then runs the action inside its
/// D-Bus dispatch. An action that runs a modal dialog (`gtk_dialog_run`)
/// keeps that dispatch open until the dialog closes: the app answers no
/// accessibility call, and the first key event it receives deadlocks it for
/// good in the bridge's key snooper (#7931). A pointer click or closing the
/// dialog's window is still safe and ends the hold.
pub(super) const ACTION_HOLD_CAP: Duration = Duration::from_secs(60 * 60);

/// How long the pid lookup before an action may take. It goes to the bus
/// daemon, not the app, and has its own bound so that an operation budget
/// the action then uses up cannot leave the action's app unheld.
pub(super) const ACTION_PID_LOOKUP_TIMEOUT: Duration = Duration::from_millis(500);

/// How often a hold rechecks that its app is alive while its probe waits.
pub(super) const ACTION_HOLD_TICK: Duration = Duration::from_secs(1);

/// The pause before the next probe when the bus refused or lost the last one.
pub(super) const ACTION_PROBE_BACKOFF: Duration = Duration::from_secs(2);

/// Maximum bytes read from `/proc/<pid>/maps` when checking for GTK 3.
pub(super) const ACTION_HOLD_MAX_MAPS: u64 = 8 << 20;

pub(super) fn exe_is_non_gtk3_browser(pid: u32) -> bool {
    let Some(name) = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|file| file.to_string_lossy().into_owned())
        })
    else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let base = lower.strip_suffix(" (deleted)").unwrap_or(&lower);
    matches!(
        base,
        "chrome"
            | "chromium"
            | "chromium-browser"
            | "electron"
            | "code"
            | "code-insiders"
            | "brave"
            | "msedge"
            | "vivaldi-bin"
            | "firefox"
            | "firefox-bin"
            | "firefox-esr"
            | "librewolf"
    )
}

/// True when `/proc/<pid>/maps` indicates a GTK 3 process using the ATK bridge,
/// excluding GTK 4, Qt (even with the GTK 3 platform theme), Chromium/Electron,
/// and Firefox so non-GTK3 toolkits pay no post-action hold cost or false key
/// refusals.
pub(super) fn maps_indicate_gtk3_atk(maps: &str) -> bool {
    maps.contains("libgtk-3.so")
        && maps.contains("libatk-bridge-2.0.so")
        && !maps.contains("libgtk-4.so")
        && !maps.contains("libQt5Gui")
        && !maps.contains("libQt6Gui")
        && !maps.contains("libcef.so")
        && !maps.contains("libelectron")
        && !maps.contains("libxul.so")
}

pub(super) fn is_gtk3_process(pid: u32) -> bool {
    use std::io::Read;
    if exe_is_non_gtk3_browser(pid) {
        return false;
    }
    let Ok(file) = std::fs::File::open(format!("/proc/{pid}/maps")) else {
        return false;
    };
    let mut maps = String::new();
    if file
        .take(ACTION_HOLD_MAX_MAPS)
        .read_to_string(&mut maps)
        .is_err()
    {
        return false;
    }
    maps_indicate_gtk3_atk(&maps)
}

/// The element actions sent to one app that are not yet proven to have
/// returned. Kept only while there is one.
#[derive(Default)]
pub(super) struct Hold {
    pub(super) running: tokio::sync::watch::Sender<usize>,
    /// One probe per app is in flight at a time: a probe dropped on a timeout
    /// would still sit in the wedged app's queue, and hundreds of them would
    /// hit the daemon's pending-reply limit.
    pub(super) probing: tokio::sync::Mutex<()>,
}

/// Held apps by pid. An action outlives the call that sent it, and a later
/// call has to know before it sends that app a key.
pub(super) static HOLDS: LazyLock<Mutex<HashMap<u32, Arc<Hold>>>> = LazyLock::new(Default::default);

/// Holds `pid` from before `doAction` is sent. Dropping it, which includes a
/// call cancelled mid-await, runs `probe` behind the action, and the action
/// counts as running until the probe resolves.
pub(super) struct ActionHold<P: Future<Output = ()> + Send + 'static> {
    pub(super) pid: u32,
    pub(super) hold: Arc<Hold>,
    pub(super) probe: Option<P>,
}

impl<P: Future<Output = ()> + Send + 'static> ActionHold<P> {
    pub(super) fn arm(pid: u32, probe: P) -> Self {
        let mut holds = HOLDS.lock().unwrap();
        let hold = holds.entry(pid).or_default().clone();
        hold.running.send_modify(|running| *running += 1);
        Self {
            pid,
            hold,
            probe: Some(probe),
        }
    }
}

impl<P: Future<Output = ()> + Send + 'static> Drop for ActionHold<P> {
    fn drop(&mut self) {
        let (pid, hold, probe) = (self.pid, self.hold.clone(), self.probe.take());
        runtime().spawn(async move {
            {
                let _turn = hold.probing.lock().await;
                if let Some(probe) = probe {
                    probe.await;
                }
            }
            let mut holds = HOLDS.lock().unwrap();
            hold.running.send_modify(|running| *running -= 1);
            if *hold.running.borrow() == 0 {
                holds.remove(&pid);
            }
        });
    }
}

/// The pid of the process that owns the action's bus name, queried directly
/// from `org.freedesktop.DBus` without constructing a property-caching proxy.
pub(super) async fn action_app_pid(ap: &atspi::proxy::action::ActionProxy<'_>) -> Option<u32> {
    let conn = ap.inner().connection();
    let dest = ap.inner().destination().as_str();
    let lookup = async {
        let reply = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(dest,),
            )
            .await?;
        reply.body().deserialize::<u32>()
    };
    match tokio::time::timeout(ACTION_PID_LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(pid)) => Some(pid),
        Ok(Err(error)) => {
            tracing::debug!("action app pid lookup failed: {error}");
            None
        }
        Err(_) => {
            tracing::debug!("action app pid lookup timed out");
            None
        }
    }
}

/// What one `GetState` probe sent behind an action says about the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeReply {
    /// The app's dispatch answered, or the app is gone from the bus: the
    /// action has returned.
    Answered,
    /// The bus daemon gave up waiting for the app. The probe is no longer
    /// pending anywhere, so the next one can be sent.
    Expired,
    /// The bus refused the probe or the connection failed: the app's state
    /// is unknown. Wait before asking again.
    Unknown,
}

/// Classify a probe reply: `Ok` is an answer, `Err` carries the D-Bus error
/// name when the reply was an error message, `None` for a connection error.
/// Only explicit object-dispatch errors from the app or no-owner bus errors
/// release the hold; daemon timeouts expire the single probe, and all other
/// errors (such as `Disconnected`, `AccessDenied`, `Failed`, `IOError`, or
/// `LimitsExceeded`) stay `Unknown` so the hold is never falsely dropped.
pub(super) fn probe_reply(reply: std::result::Result<(), Option<&str>>) -> ProbeReply {
    match reply {
        Ok(())
        | Err(Some(
            "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.InvalidArgs"
            | "org.freedesktop.DBus.Error.UnknownProperty"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.ServiceUnknown",
        )) => ProbeReply::Answered,
        Err(Some(
            "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut",
        )) => ProbeReply::Expired,
        Err(_) => ProbeReply::Unknown,
    }
}

pub(super) fn probe_error_name(error: &zbus::Error) -> Option<String> {
    match error {
        zbus::Error::MethodError(name, _, _) => Some(name.to_string()),
        zbus::Error::FDO(error) => Some(zbus::DBusError::name(&**error).to_string()),
        _ => None,
    }
}

/// Resolve once a `GetState` call queued behind the action is answered, the
/// app exits, or [`ACTION_HOLD_CAP`] passes.
pub(super) async fn action_returned(
    conn: atspi::zbus::Connection,
    bus: String,
    path: String,
    pid: u32,
) {
    let started = std::time::Instant::now();
    let over = || !crate::proc_fs::is_process_live(pid) || started.elapsed() >= ACTION_HOLD_CAP;
    while !over() {
        let probe = conn.call_method(
            Some(bus.as_str()),
            path.as_str(),
            Some("org.a11y.atspi.Accessible"),
            "GetState",
            &(),
        );
        tokio::pin!(probe);
        let reply = loop {
            tokio::select! {
                reply = &mut probe => break reply,
                _ = tokio::time::sleep(ACTION_HOLD_TICK) => if over() { return },
            }
        };
        let verdict = match &reply {
            Ok(_) => probe_reply(Ok(())),
            Err(error) => probe_reply(Err(probe_error_name(error).as_deref())),
        };
        match verdict {
            ProbeReply::Answered => return,
            ProbeReply::Expired => {}
            ProbeReply::Unknown => {
                tracing::debug!(
                    "action hold probe for pid {pid} inconclusive: {:?}",
                    reply.err()
                );
                tokio::time::sleep(ACTION_PROBE_BACKOFF).await;
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn hold_app(pid: u32, probe: impl Future<Output = ()> + Send + 'static) {
    drop(ActionHold::arm(pid, probe));
}

/// True when any app currently has an active element-action hold (non-waiting).
pub(crate) fn has_held_apps() -> bool {
    !HOLDS.lock().unwrap().is_empty()
}

/// True when `pid` currently has an active element-action hold (non-waiting).
pub(crate) fn is_app_held(pid: u32) -> bool {
    HOLDS.lock().unwrap().contains_key(&pid)
}

/// True when an element action sent to `pid` has not returned after `wait`:
/// the app is most likely running a dialog inside that action.
pub(crate) async fn action_still_running(pid: u32, wait: Duration) -> bool {
    let Some(hold) = HOLDS.lock().unwrap().get(&pid).cloned() else {
        return false;
    };
    let mut running = hold.running.subscribe();
    let returned = tokio::time::timeout(wait, running.wait_for(|running| *running == 0)).await;
    returned.is_err()
}

/// The pids whose element action has still not returned after `wait`.
pub(crate) async fn apps_still_running_action(wait: Duration) -> Vec<u32> {
    let held: Vec<u32> = HOLDS.lock().unwrap().keys().copied().collect();
    let deadline = tokio::time::Instant::now() + wait;
    let mut running = Vec::new();
    for pid in held {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if action_still_running(pid, left).await {
            running.push(pid);
        }
    }
    running
}

#[cfg(test)]
mod action_hold_tests {
    use super::{
        action_still_running, hold_app, is_app_held, maps_indicate_gtk3_atk, probe_reply, runtime,
        ActionHold, ProbeReply,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn only_the_app_or_a_bus_without_it_releases_a_hold() {
        for name in [
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.TimedOut",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Expired, "{name}");
        }
        for name in [
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "org.freedesktop.DBus.Error.NoMemory",
            "org.freedesktop.DBus.Error.Disconnected",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.Failed",
            "org.freedesktop.DBus.Error.IOError",
            "org.example.UnexpectedError",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Unknown, "{name}");
        }
        assert_eq!(probe_reply(Err(None)), ProbeReply::Unknown);

        assert_eq!(probe_reply(Ok(())), ProbeReply::Answered);
        for name in [
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.InvalidArgs",
            "org.freedesktop.DBus.Error.UnknownProperty",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Answered, "{name}");
        }
    }

    #[test]
    fn gtk3_detection_excludes_other_toolkits_and_browsers() {
        let gtk3 = "7f00-7f10 r-xp 0 /usr/lib/libgtk-3.so.0.2409.32\n\
                    7f10-7f20 r-xp 0 /usr/lib/libatk-bridge-2.0.so.0.0.0\n";
        assert!(maps_indicate_gtk3_atk(gtk3));
        assert!(!maps_indicate_gtk3_atk(
            "7f00-7f10 r-xp 0 /usr/lib/libgtk-3.so.0\n"
        ));
        assert!(!maps_indicate_gtk3_atk(
            "7f10-7f20 r-xp 0 /usr/lib/libatk-bridge-2.0.so.0\n"
        ));
        assert!(!maps_indicate_gtk3_atk(
            "7f00-7f10 r-xp 0 /usr/lib/libgtk-4.so.1\n"
        ));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libgtk-4.so.1\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libQt6Gui.so.6\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libQt5Gui.so.5\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libcef.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/electron/libelectron.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/firefox/libxul.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(""));
    }

    #[test]
    fn an_app_is_held_until_its_latest_action_returns() {
        let pid = u32::MAX - 1;
        let still_running =
            || runtime().block_on(action_still_running(pid, Duration::from_millis(20)));
        assert!(!still_running());

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let (end_first, first_ended) = tokio::sync::oneshot::channel::<()>();
        let first_started = Arc::new(tokio::sync::Notify::new());
        let (first_done_tx, mut first_done_rx) = tokio::sync::watch::channel(false);
        {
            let active = active.clone();
            let max_active = max_active.clone();
            let first_started = first_started.clone();
            hold_app(pid, async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                first_started.notify_one();
                let _ = first_ended.await;
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = first_done_tx.send(true);
            });
        }
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), first_started.notified()).await
            })
            .expect("first probe started");
        assert!(still_running());

        let (end_second, second_ended) = tokio::sync::oneshot::channel::<()>();
        let second_started = Arc::new(tokio::sync::Notify::new());
        {
            let active = active.clone();
            let max_active = max_active.clone();
            let second_started = second_started.clone();
            hold_app(pid, async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                second_started.notify_one();
                let _ = second_ended.await;
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        // The second hold waits behind the first so only one probe runs at a time.
        assert_eq!(active.load(Ordering::SeqCst), 1);

        end_first.send(()).unwrap();
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    first_done_rx.wait_for(|&done| done).await.unwrap();
                    second_started.notified().await;
                })
                .await
            })
            .expect("first probe completed and worker started second probe");
        assert!(
            still_running(),
            "an earlier action's return released a later one"
        );
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        end_second.send(()).unwrap();
        assert!(!runtime().block_on(action_still_running(pid, Duration::from_secs(5))));
        assert!(!is_app_held(pid));
    }

    #[test]
    fn dropping_armed_hold_guard_on_cancel_starts_probe_and_keeps_holding() {
        let pid = u32::MAX - 3;
        let probe_started = Arc::new(tokio::sync::Notify::new());
        let (end_probe, probe_ended) = tokio::sync::oneshot::channel::<()>();
        let started_flag = Arc::new(AtomicBool::new(false));
        let guard = ActionHold::arm(pid, {
            let probe_started = probe_started.clone();
            let started_flag = started_flag.clone();
            async move {
                started_flag.store(true, Ordering::SeqCst);
                probe_started.notify_one();
                let _ = probe_ended.await;
            }
        });
        assert!(is_app_held(pid));
        assert!(runtime().block_on(action_still_running(pid, Duration::from_millis(20))));
        assert!(
            !started_flag.load(Ordering::SeqCst),
            "probe must not start until doAction completes or is cancelled"
        );

        let timed_out = runtime().block_on(async move {
            tokio::time::timeout(Duration::from_millis(10), async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })
            .await
            .is_err()
        });
        assert!(timed_out);
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), probe_started.notified()).await
            })
            .expect("probe started when cancelled guard dropped");
        assert!(is_app_held(pid));

        end_probe.send(()).unwrap();
        assert!(!runtime().block_on(action_still_running(pid, Duration::from_secs(5))));
        assert!(!is_app_held(pid));
    }
}
