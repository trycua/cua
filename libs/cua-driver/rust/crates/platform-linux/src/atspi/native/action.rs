// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Element actions. Each is sent at most once.

use super::*;

/// Activation verbs an AT-SPI action name may carry. Compared against the
/// segment after the last `.`, because GTK4 exposes namespaced action names
/// (`buffer.delete-line`, `clipboard.copy`) while GTK3/Qt expose bare ones
/// (`click`, `activate`).
pub(super) const ACTIVATION_VERBS: &[&str] = &[
    "click",
    // Chromium exposes this on a static/text node whose clickable target is an
    // ancestor. Dropping it would take away a working path.
    "clickancestor",
    "activate",
    "press",
    "invoke",
    "toggle",
    "open",
    "jump",
    "dodefault",
];

/// Chromium exposes these on checkboxes, radio buttons and ARIA toggle
/// buttons (an unchecked radio offers only `check`). They are not globally
/// safe activation names: an unrelated widget may advertise a namespaced
/// action ending in `check`, so the role gate is mandatory.
pub(super) const CHECKABLE_ACTIVATION_VERBS: &[&str] = &["check", "uncheck"];

pub(super) fn normalized_action_verb(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or(name)
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Is this action name an activation — the AT-SPI analogue of a click?
///
/// Position is not meaning. A GTK4 text view advertises fifteen actions whose
/// first is `buffer.delete-line`, so actuating "action 0" there deletes a line
/// of the user's document instead of placing a caret.
pub(super) fn is_activation_action(name: &str) -> bool {
    let verb = normalized_action_verb(name);
    ACTIVATION_VERBS.contains(&verb.as_str())
}

/// Roles whose Chromium `check` / `uncheck` action is their click.
pub(super) fn is_checkable_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box" | "checkbox" | "radio button" | "toggle button"
    )
}

/// Index of the action to actuate, or `None` when the element advertises no
/// activation. `None` must not fall back to index 0: firing an arbitrary
/// action is worse than reporting that there is nothing to fire.
pub(super) fn activation_index(role: &str, actions: &[String]) -> Option<usize> {
    actions.iter().position(|action| {
        is_activation_action(action)
            || (is_checkable_role(role)
                && CHECKABLE_ACTIVATION_VERBS.contains(&normalized_action_verb(action).as_str()))
    })
}

/// The at-point activation rule. The deepest node under the point may fire
/// any activation it advertises unless it is a container (a click on a
/// container's empty area must not open its current selection); an ancestor
/// may only be fired when it is neither a container nor a `canvas` (a drawing
/// surface whose `activate` means "open the selection" once it has children).
pub(super) fn at_point_activation_index(
    role: &str,
    actions: &[String],
    is_deepest_hit: bool,
) -> Option<usize> {
    if is_container_role(role)
        || crate::at_point_policy::is_top_level_shell_role(role)
        || is_web_document_role(role)
    {
        return None;
    }
    if !is_deepest_hit && role.trim().eq_ignore_ascii_case("canvas") {
        return None;
    }
    activation_index(role, actions)
}

/// What an at-point accessibility click did, for the tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtPointHit {
    /// AT-SPI action name fired (`activate`, `click`), or `select_child`
    /// when the item was selected through its container's Selection
    /// interface instead.
    pub action: String,
    pub role: String,
    pub name: String,
    /// D-Bus object path of the node acted on.
    pub path: String,
    /// Set on the Selection route: the item that is now selected.
    pub selected: Option<String>,
    /// Selection route only: `Selection.IsChildSelected` read back true.
    pub selection_verified: bool,
}

impl AtPointHit {
    pub fn fired(action: String, role: String, name: String, path: String) -> Self {
        Self {
            action,
            role,
            name,
            path,
            selected: None,
            selection_verified: false,
        }
    }

    /// `hit: push button "Restore" action=activate path=...` /
    /// `selected: canvas "file.txt" ...`.
    pub fn describe(&self) -> String {
        match &self.selected {
            Some(item) => format!(
                "selected: {} \"{}\" (Selection.SelectChild on its container{})",
                self.role,
                item,
                if self.selection_verified {
                    ", read back as selected"
                } else {
                    ", selection not read back"
                }
            ),
            None => format!(
                "hit: {} \"{}\" action={} path={}",
                self.role, self.name, self.action, self.path
            ),
        }
    }
}

/// Budget for a single cached-object action: a handful of round-trips to one
/// live object, never a walk.
pub(super) const REF_ACTION_BUDGET: Duration = Duration::from_secs(3);

pub(super) fn raw_ref(object_ref: &ObjectRef) -> RawObjectRef {
    RawObjectRef {
        name: object_ref.bus.clone(),
        path: object_ref.path.clone(),
    }
}

/// Current action names of an Action proxy, index-aligned with `do_action`.
pub(super) async fn action_names(ap: &atspi::proxy::action::ActionProxy<'_>) -> Vec<String> {
    let n = call(ap.n_actions()).await.and_then(|r| r.ok()).unwrap_or(0);
    let mut names = Vec::with_capacity(n.max(0) as usize);
    for i in 0..n {
        names.push(
            call(ap.get_name(i))
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default(),
        );
    }
    names
}

/// The snapshot-cached object no longer answers on the bus (or never did):
/// the observation is stale and must not be retargeted by index.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CachedElementGone(pub String);

/// An AT-SPI request that changes the application (an `EditableText` write or
/// a `doAction`) was sent, and its call then failed or did not answer in time.
/// The application may have acted on it, so the caller must not send the same
/// input through another route or report it as undelivered.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct InputMayHaveLanded(pub String);

/// Qt applies an `EditableText` write to a single-line field (a line edit,
/// spin box or date edit) as `QLineEdit::setText`, which skips the field's
/// validator and input mask and is not a user edit. Nothing was sent.
#[derive(Debug, thiserror::Error)]
#[error(
    "Qt applies an accessibility write to a single-line field as setText, which skips \
     the field's validator and input mask"
)]
pub struct QtLineEditSetsText;

/// Toolkits can queue work after accepting an accessibility action.
/// Observe a paint of this window or an owned structural change. Neither
/// counts as proof of delivery. Unobservable renderer work retains the
/// previous bounded grace, including on non-X11 desktops.
pub(super) fn before_action() -> Option<cua_driver_core::desktop_state::DesktopSnapshot> {
    use cua_driver_core::desktop_state::{desktop, DesktopMode};
    (!DesktopMode::foreground()).then(|| desktop().snapshot())
}

pub(super) async fn after_action(before: Option<cua_driver_core::desktop_state::DesktopSnapshot>) {
    let Some(before) = before else {
        return;
    };
    use cua_driver_core::desktop_state::{desktop, Dispatch};
    let target = Dispatch::current().target();
    let end = std::time::Instant::now() + Duration::from_millis(50);
    loop {
        let current = desktop().snapshot();
        let now = std::time::Instant::now();
        if now >= end || desktop().reaction_since(before, target, end) {
            break;
        }
        desktop().changed_since(current, end - now).await;
    }
}

/// Send one AT-SPI request that changes the application, bounded by the
/// operation deadline. Once the request is polled it may have reached the
/// application, so an error reply or a missing answer is
/// [`InputMayHaveLanded`], never a plain failure to route around.
pub(super) async fn send_input<T, E: std::fmt::Display>(
    req: crate::input::Request<'_>,
    request: &str,
    call: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    req.admit(|| ())?;
    match tokio::time::timeout(remaining_budget(), call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(InputMayHaveLanded(format!("{request} failed: {error}")).into()),
        Err(_) => Err(InputMayHaveLanded(format!("{request} did not answer in time")).into()),
    }
}

/// Send `doAction(index)`. `Some(accepted)` is the toolkit's answer and `None`
/// an unanswered call (dispatched, outcome unknown). An error reply is
/// [`InputMayHaveLanded`]: the toolkit may have run the action before failing.
///
/// The app's pid is looked up before the action is sent (refusing to send
/// unheld if the daemon cannot identify the owner). For GTK 3 apps using the
/// ATK bridge, the hold is armed *before* dispatching `doAction`, with a `Drop`
/// guard that starts the single queued `GetState` probe once the call finishes
/// or is cancelled mid-await by an outer backstop.
pub(super) async fn do_action(
    req: crate::input::Request<'_>,
    ap: &atspi::proxy::action::ActionProxy<'_>,
    index: i32,
) -> Result<Option<bool>> {
    req.admit(|| ())?;
    if remaining_budget().is_zero() {
        return Ok(None);
    }
    let Some(pid) = action_app_pid(ap).await else {
        return Err(anyhow!(
            "could not resolve pid for AT-SPI target {}; refusing to send doAction unheld",
            ap.inner().destination()
        ));
    };
    if remaining_budget().is_zero() {
        return Ok(None);
    }
    let hold = is_gtk3_process(pid).then(|| {
        let target = ap.inner();
        ActionHold::arm(
            pid,
            action_returned(
                target.connection().clone(),
                target.destination().to_string(),
                target.path().to_string(),
                pid,
            ),
        )
    });
    req.admit(|| ())?;
    let sent = call(ap.do_action(index)).await;
    drop(hold);
    match sent {
        Some(Ok(accepted)) => Ok(Some(accepted)),
        Some(Err(error)) => Err(InputMayHaveLanded(format!("doAction failed: {error}")).into()),
        None => Ok(None),
    }
}

#[cfg(test)]
pub(crate) mod input_dispatch_tests {
    use super::{
        accessible_role_name, bounded_for, do_action, run_menu_command, runtime,
        write_editable_text, InputMayHaveLanded,
    };
    use std::io::BufRead;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const SERVICE: &str = "org.cua.FakeAccessible";
    const PATH: &str = "/org/a11y/atspi/accessible/1";

    pub(crate) struct PrivateBus {
        daemon: Child,
        _socket_dir: tempfile::TempDir,
    }
    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// A field whose toolkit answers by the text it is given. Every call that
    /// reaches it is logged: that log is what the user would see typed.
    struct Field(Arc<Mutex<Vec<String>>>);
    #[zbus::interface(name = "org.a11y.atspi.EditableText")]
    impl Field {
        async fn insert_text(
            &self,
            _position: i32,
            text: &str,
            _length: i32,
        ) -> zbus::fdo::Result<bool> {
            self.0.lock().unwrap().push(format!("insert:{text}"));
            match text {
                "raises" => Err(zbus::fdo::Error::Failed("raised after inserting".into())),
                "stalls" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(true)
                }
                "declined" => Ok(false),
                _ => Ok(true),
            }
        }
        fn set_text_contents(&self, new_contents: &str) -> bool {
            self.0.lock().unwrap().push(format!("set:{new_contents}"));
            true
        }
    }

    /// Action 0 runs, action 1 is declined, any other runs and then raises.
    struct Button(Arc<Mutex<Vec<String>>>);
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl Button {
        fn do_action(&self, index: i32) -> zbus::fdo::Result<bool> {
            self.0.lock().unwrap().push(format!("action:{index}"));
            match index {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(zbus::fdo::Error::Failed("raised after acting".into())),
            }
        }
    }

    /// Passive labels, one per `doAction` behavior, under [`LABELS`].
    const LABELS: &str = "/org/a11y/atspi/accessible/label";
    const LABEL_REPLIES: [&str; 4] = ["acts", "declines", "raises", "stalls"];

    /// A `label` with an Action: a passive node the at-point hit-test fires
    /// only as its last resort.
    struct Label;
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Label {
        fn get_role_name(&self) -> String {
            "label".into()
        }
        fn get_interfaces(&self) -> Vec<String> {
            vec![
                "org.a11y.atspi.Accessible".into(),
                "org.a11y.atspi.Action".into(),
            ]
        }
        #[zbus(property)]
        fn name(&self) -> String {
            "Label".into()
        }
    }

    /// An AccessKit-style accessible: `GetRole` is implemented, `GetRoleName`
    /// is not.
    const GET_ROLE_ONLY: &str = "/org/a11y/atspi/accessible/get_role_only";

    struct GetRoleOnly;
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl GetRoleOnly {
        fn get_role(&self) -> u32 {
            atspi::Role::Button as u32
        }
    }

    /// The label's one action, `click`, answers as `reply` says.
    struct LabelAction {
        reply: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl LabelAction {
        #[zbus(property, name = "NActions")]
        fn n_actions(&self) -> i32 {
            1
        }
        fn get_name(&self, _index: i32) -> String {
            "click".into()
        }
        async fn do_action(&self, _index: i32) -> zbus::fdo::Result<bool> {
            self.log
                .lock()
                .unwrap()
                .push(format!("label:{}", self.reply));
            match self.reply {
                "declines" => Ok(false),
                "raises" => Err(zbus::fdo::Error::Failed("raised after acting".into())),
                "stalls" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(true)
                }
                _ => Ok(true),
            }
        }
    }

    /// A private session bus and its address. `None` when dbus-daemon is
    /// missing.
    pub(crate) fn private_bus() -> Option<(PrivateBus, String)> {
        // An explicit config: a sandbox (Nix) has no session.conf.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>session</type>\
                 <listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                dir.path().display()
            ),
        )
        .unwrap();
        let spawned = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn();
        let mut bus = match spawned {
            Ok(daemon) => PrivateBus {
                daemon,
                _socket_dir: dir,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping: dbus-daemon is not installed");
                return None;
            }
            Err(error) => panic!("private test bus: {error}"),
        };
        let mut address = String::new();
        std::io::BufReader::new(bus.daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_owned();
        assert!(!address.is_empty(), "dbus-daemon printed no address");
        Some((bus, address))
    }

    /// A private session bus with a fake accessible serving `Field` and
    /// `Button`, and the [`LABELS`], plus a client connection. `None` when
    /// dbus-daemon is missing.
    fn fake_accessible(
        log: Arc<Mutex<Vec<String>>>,
    ) -> Option<(PrivateBus, zbus::Connection, zbus::Connection)> {
        let (bus, address) = private_bus()?;
        // Built on the AT-SPI runtime, so its worker serves the fake while a
        // test thread blocks on that runtime.
        let (service, client) = runtime().block_on(async {
            let mut service = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(SERVICE)
                .unwrap()
                .serve_at(PATH, Field(log.clone()))
                .unwrap()
                .serve_at(PATH, Button(log.clone()))
                .unwrap();
            for reply in LABEL_REPLIES {
                let path = format!("{LABELS}/{reply}");
                service = service
                    .serve_at(path.clone(), Label)
                    .unwrap()
                    .serve_at(
                        path,
                        LabelAction {
                            reply,
                            log: log.clone(),
                        },
                    )
                    .unwrap();
            }
            let service = service
                .serve_at(GET_ROLE_ONLY, GetRoleOnly)
                .unwrap()
                .build()
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            (service, client)
        });
        Some((bus, service, client))
    }

    /// A write that shows up only after the field announced it, and a popup
    /// elsewhere in the same application.
    #[test]
    fn a_change_is_waited_for_on_the_object_or_the_app_that_announces_it() {
        let Some((_bus, service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        runtime().block_on(async {
            const HOUR: Duration = Duration::from_secs(3600);
            const BRIEF: Duration = Duration::from_millis(30);
            let object = super::ObjectRef {
                bus: service.unique_name().unwrap().to_string(),
                path: PATH.into(),
            };
            let announce = async |path: &str| {
                let args = ("insert", 0, 1, "x");
                let interface = "org.a11y.atspi.Event.Object";
                let sent = service.emit_signal(None::<&str>, path, interface, "TextChanged", &args);
                sent.await.unwrap();
            };
            for (mut changes, app_wide) in [
                (super::Changes::of(&object), false),
                (super::Changes::of_app(&object), true),
            ] {
                // The first pause only subscribes: read again at once.
                let started = std::time::Instant::now();
                changes.pause_on(&client, HOUR, HOUR).await;
                let signals = changes.signals.as_mut().unwrap().as_mut().unwrap();
                assert!(!signals.next(BRIEF).await);
                let (noticed, ()) = tokio::join!(signals.next(HOUR), announce(PATH));
                assert!(noticed);
                let (noticed, ()) = tokio::join!(signals.next(BRIEF * 10), announce("/popup"));
                assert_eq!(noticed, app_wide);
                assert!(started.elapsed() < Duration::from_secs(60));
            }
        });
    }

    struct Container(i32, Arc<Mutex<Vec<String>>>);

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Container {
        #[zbus(property)]
        fn child_count(&self) -> i32 {
            self.0
        }

        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            self.1.lock().unwrap().push(self.0.to_string());
            vec![(SERVICE.into(), PATH.try_into().unwrap())]
        }
    }

    #[test]
    fn point_lookups_never_request_every_cell_of_a_sheet() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        runtime().block_on(async {
            for (i, count) in [1, 0, -1, super::CHILD_ENUMERATION_CAP as i32 + 1, i32::MAX]
                .into_iter()
                .enumerate()
            {
                let parent = super::RawObjectRef {
                    name: SERVICE.into(),
                    path: format!("{PATH}/table{i}"),
                };
                service
                    .object_server()
                    .at(parent.path.as_str(), Container(count, log.clone()))
                    .await
                    .unwrap();
                let children = super::hit_children(&client, &parent).await;
                assert_eq!(children.map(|v| v.len()), (count == 1).then_some(1));
            }
        });
        assert_eq!(*log.lock().unwrap(), ["1"]);
    }

    #[test]
    fn role_name_falls_back_to_get_role() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log) else {
            return;
        };
        let role = runtime().block_on(async {
            let acc = atspi::proxy::accessible::AccessibleProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(GET_ROLE_ONLY)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap();
            accessible_role_name(&acc).await
        });
        assert_eq!(role.unwrap().unwrap(), atspi::Role::Button.name());
    }

    #[test]
    fn a_frame_handle_survives_reordering_but_never_selects_another_registration() {
        use super::{registration_frame, registration_window_id, RawObjectRef, ResolvedApp};
        let Some((_bus, _service, client)) = fake_accessible(Default::default()) else {
            return;
        };
        let pid = 123;
        let frame = |bus: &str, path: &str| RawObjectRef {
            name: bus.into(),
            path: path.into(),
        };
        let make_app = |bus: &'static str| ResolvedApp {
            app: runtime()
                .block_on(
                    atspi::proxy::accessible::AccessibleProxy::builder(&client)
                        .destination(bus)
                        .unwrap()
                        .path(PATH)
                        .unwrap()
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build(),
                )
                .unwrap(),
            children: Some(vec![frame(bus, PATH), frame(bus, GET_ROLE_ONLY)]),
            scoped_frame: None,
        };
        let mut apps = [make_app(":1.21"), make_app(":1.22")];
        let id = registration_window_id(pid, ":1.21", &frame(":1.21", PATH));
        assert!(super::is_registration_window(id));
        assert!(id < 1 << 53);
        assert!(!super::is_registration_window(
            super::accessibility_window_id(pid, 0)
        ));
        for a in 0..2 {
            for b in 0..2 {
                assert_eq!(registration_frame(pid, id, &apps), Some((a, b)));
                assert_eq!(registration_frame(pid + 1, id, &apps), None);
                apps[a].children.as_mut().unwrap().reverse();
            }
            apps.reverse();
        }
        assert_eq!(registration_frame(pid, id, &apps[1..]), None);
        apps[1] = make_app(":1.21");
        assert_eq!(registration_frame(pid, id, &apps), None);
    }

    fn landed(error: &anyhow::Error) -> bool {
        error.is::<InputMayHaveLanded>()
    }

    #[test]
    fn a_sent_write_or_action_that_fails_is_never_sent_again() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        let field = runtime().block_on(async {
            atspi::proxy::editable_text::EditableTextProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let button = runtime().block_on(async {
            atspi::proxy::action::ActionProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let write = |text: &str, budget: Duration| {
            bounded_for(
                budget,
                write_editable_text(
                    crate::input::Request::default(),
                    &field,
                    0,
                    text,
                    text.chars().count() as i32,
                ),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };
        let take = || std::mem::take(&mut *log.lock().unwrap());

        // Answered writes keep their rungs: an insert, or a declined insert
        // followed by SetTextContents.
        assert!(write("typed", Duration::from_secs(3)).unwrap());
        assert_eq!(take(), ["insert:typed"]);
        assert!(write("declined", Duration::from_secs(3)).unwrap());
        assert_eq!(take(), ["insert:declined", "set:declined"]);

        // An insert that raised may have written: the field gets it once.
        let raised = write("raises", Duration::from_secs(3)).unwrap_err();
        assert!(landed(&raised), "{raised:#}");
        assert_eq!(take(), ["insert:raises"]);

        // Same for an insert that never answers within the budget.
        let stalled = write("stalls", Duration::from_millis(300)).unwrap_err();
        assert!(landed(&stalled), "{stalled:#}");
        assert!(
            stalled.to_string().contains("did not answer"),
            "{stalled:#}"
        );
        assert_eq!(take(), ["insert:stalls"]);

        // doAction: the toolkit's answer is kept; an error reply may have
        // acted.
        let act = |index: i32| {
            bounded_for(
                Duration::from_secs(3),
                do_action(crate::input::Request::default(), &button, index),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };
        assert_eq!(act(0).unwrap(), Some(true));
        assert_eq!(act(1).unwrap(), Some(false));
        let raised = act(2).unwrap_err();
        assert!(landed(&raised), "{raised:#}");
        assert!(crate::atspi::input_may_have_landed(
            &raised.context("context added by a caller")
        ));
        assert_eq!(take(), ["action:0", "action:1", "action:2"]);
    }

    /// A GTK 3 app running a modal dialog inside an action: the bus daemon
    /// answers each `GetState` for it with the next of `errors`, then the app
    /// answers once the dialog closes.
    struct ModalApp {
        errors: Mutex<Vec<zbus::fdo::Error>>,
        dialog_closed: Arc<tokio::sync::Notify>,
        third_call: Arc<tokio::sync::Notify>,
        calls: Arc<Mutex<usize>>,
    }
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl ModalApp {
        async fn get_state(&self) -> zbus::fdo::Result<Vec<u32>> {
            let call_no = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let error = self.errors.lock().unwrap().pop();
            if let Some(error) = error {
                return Err(error);
            }
            if call_no == 3 {
                self.third_call.notify_one();
            }
            self.dialog_closed.notified().await;
            Ok(vec![0, 0])
        }
    }

    #[test]
    fn a_hold_outlasts_bus_timeouts_and_limits_and_ends_when_the_app_answers() {
        let Some((_bus, service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        let dialog_closed = Arc::new(tokio::sync::Notify::new());
        let third_call = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(Mutex::new(0));
        let path = format!("{PATH}/modal");
        runtime()
            .block_on(service.object_server().at(
                path.as_str(),
                ModalApp {
                    errors: Mutex::new(vec![
                        zbus::fdo::Error::LimitsExceeded("too many pending replies".into()),
                        zbus::fdo::Error::NoReply("no reply within the timeout".into()),
                    ]),
                    dialog_closed: dialog_closed.clone(),
                    third_call: third_call.clone(),
                    calls: calls.clone(),
                },
            ))
            .unwrap();
        let hold = runtime().spawn(super::action_returned(
            client.clone(),
            SERVICE.into(),
            path,
            std::process::id(),
        ));
        // NoReply sends the next probe at once; LimitsExceeded waits out the
        // backoff first. Neither ends the hold.
        runtime()
            .block_on(async {
                tokio::time::timeout(
                    super::ACTION_PROBE_BACKOFF + Duration::from_secs(10),
                    third_call.notified(),
                )
                .await
            })
            .expect("third probe arrived after NoReply and LimitsExceeded backoff");
        assert!(!hold.is_finished(), "a bus error released the hold");
        assert_eq!(*calls.lock().unwrap(), 3, "one probe at a time");

        dialog_closed.notify_one();
        runtime()
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), hold).await })
            .expect("the app's answer released the hold")
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[test]
    fn an_action_that_uses_up_the_budget_still_finds_its_app() {
        let Some((_bus, _service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        let button = runtime().block_on(async {
            atspi::proxy::action::ActionProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let pid = bounded_for(
            Duration::ZERO,
            async { Ok(super::action_app_pid(&button).await) },
            || Err(anyhow::anyhow!("operation backstop")),
        );
        assert_eq!(pid.unwrap(), Some(std::process::id()));
    }

    #[test]
    fn a_menu_command_that_was_sent_is_never_refused() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        let action_at = |path: String| {
            runtime().block_on(async {
                atspi::proxy::action::ActionProxy::builder(&client)
                    .destination(SERVICE)
                    .unwrap()
                    .path(path)
                    .unwrap()
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await
                    .unwrap()
            })
        };
        let button = action_at(PATH.into());
        let stalling = action_at(format!("{LABELS}/stalls"));
        let run = |action: &atspi::proxy::action::ActionProxy<'_>, index: i32| {
            bounded_for(
                Duration::from_millis(600),
                run_menu_command(action, index, 2),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };

        assert!(run(&button, 0).unwrap(), "an accepted command answered");
        // A command that opens a dialog answers once it closes: it was sent,
        // so it is not refused.
        assert!(!run(&stalling, 0).unwrap());
        // An error reply may follow the command.
        assert!(landed(&run(&button, 2).unwrap_err()));
        // Only a declined command is refused.
        let declined = run(&button, 1).unwrap_err();
        assert!(!landed(&declined));
        assert!(declined.to_string().contains("rejected"), "{declined:#}");
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            ["action:0", "label:stalls", "action:2", "action:1"]
        );
    }

    #[test]
    fn a_passive_hit_that_was_sent_never_reaches_the_full_walk() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        // One at-point click on a label: the GetAccessibleAtPoint tier fires
        // it, then the tier decision says whether the full walk runs.
        let click = |reply: &str| {
            let path = format!("{LABELS}/{reply}");
            let chain = runtime().block_on(async {
                let acc = super::AccessibleProxy::builder(&client)
                    .destination(SERVICE)
                    .unwrap()
                    .path(path.clone())
                    .unwrap()
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await
                    .unwrap();
                vec![super::HitNode {
                    acc,
                    oref: super::RawObjectRef {
                        name: SERVICE.into(),
                        path,
                    },
                }]
            });
            let live = bounded_for(
                Duration::from_millis(600),
                super::actuate_chain(crate::input::Request::default(), &chain, 1, 1, false),
                || Ok(None),
            );
            let mut walked = false;
            let outcome = crate::atspi::walk_unless_fired(live, || {
                walked = true;
                Ok(None)
            });
            (outcome, walked, std::mem::take(&mut *log.lock().unwrap()))
        };

        // A doAction that does not answer was dispatched: a hit, so the
        // full walk, which would send it again, never runs.
        let (outcome, walked, sent) = click("stalls");
        let hit = outcome
            .unwrap()
            .expect("an unanswered passive action is a hit");
        assert_eq!((hit.action.as_str(), hit.role.as_str()), ("click", "label"));
        assert!(!walked, "the full walk ran after a dispatched action");
        assert_eq!(sent, ["label:stalls"]);

        // Same for an accepted action, and for an error reply, which may
        // have acted.
        let (outcome, walked, sent) = click("acts");
        assert!(outcome.unwrap().is_some());
        assert!(!walked);
        assert_eq!(sent, ["label:acts"]);
        let (outcome, walked, sent) = click("raises");
        assert!(landed(&outcome.unwrap_err()));
        assert!(!walked);
        assert_eq!(sent, ["label:raises"]);

        // Only a declined action fired nothing: the full walk runs.
        let (outcome, walked, sent) = click("declines");
        assert!(outcome.unwrap().is_none());
        assert!(
            walked,
            "a declined action must leave the point to the next tier"
        );
        assert_eq!(sent, ["label:declines"]);
    }
}

/// Open a cached accessible and prove it is still alive (one role read).
pub(super) async fn live_accessible<'a>(
    conn: &'a AccessibilityConnection,
    object_ref: &ObjectRef,
) -> Result<(AccessibleProxy<'a>, String)> {
    let acc = match call(accessible_for(conn, &raw_ref(object_ref))).await {
        Some(Ok(acc)) => acc,
        Some(Err(error)) => {
            return Err(CachedElementGone(format!("cached element unreachable: {error}")).into())
        }
        None => return Err(anyhow!("cached element did not answer in time")),
    };
    let role = match accessible_role_name(&acc).await {
        Some(Ok(role)) => role,
        Some(Err(error)) => {
            return Err(CachedElementGone(format!("cached element is gone: {error}")).into())
        }
        None => return Err(anyhow!("cached element did not answer in time")),
    };
    Ok((acc, role))
}

/// [`perform_action`] on a snapshot-cached element identity. Same contract:
/// `Ok((action_name, suspected_noop))`. Errors when the object no longer
/// exists so the caller can fall back to resolving the index afresh, except
/// for [`InputMayHaveLanded`]: the action was sent and must not be repeated.
pub(crate) fn perform_action_ref(
    req: crate::input::Request<'_>,
    object_ref: &ObjectRef,
) -> Result<(String, bool, bool)> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let ap = proxies
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            let actions = action_names(&ap).await;
            let suspected_noop = actions.is_empty() || is_passive_role(&role);
            let chosen = activation_index(&role, &actions)
                .ok_or_else(|| anyhow!("element does not advertise a safe activation action"))?;
            // See `perform_action`'s `unacknowledged`: an unanswered doAction
            // is unknown, not dispatched-implies-success, and must not be
            // folded into `rejected`/`suspected_noop` (which would claim the
            // toolkit declined it) nor silently reported as a plain success.
            let mut unacknowledged = false;
            let before = before_action();
            let rejected = match do_action(req, &ap, chosen as i32).await? {
                Some(accepted) => !accepted,
                // The request was delivered; a GTK item whose action opens a
                // dialog (nested main loop) only replies once that dialog
                // closes. Treat the timeout as dispatched-but-unconfirmed:
                // falling back to another route would fire the item twice.
                None => {
                    tracing::debug!("doAction dispatched but not acknowledged in time");
                    unacknowledged = true;
                    false
                }
            };
            if !unacknowledged && !rejected {
                after_action(before).await;
            }
            Ok((
                actions.get(chosen).cloned().unwrap_or_default(),
                suspected_noop || rejected,
                unacknowledged,
            ))
        },
        || Err(anyhow!("perform_action (cached element) timed out")),
    )
}

/// Whether a snapshot-cached element is currently on screen: its own AT-SPI
/// state set carries `Showing` (a GTK menu item whose menu is closed, or a
/// widget on an unmapped notebook page, lacks it even though the object
/// still exists). `Ok(true)` when the toolkit exposes no state set.
pub(crate) fn element_showing_ref(object_ref: &ObjectRef) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            match call(acc.get_state()).await {
                Some(Ok(state)) => Ok(is_showing_state(&state)),
                Some(Err(_)) => Ok(true),
                None => Err(anyhow!("cached element did not answer in time")),
            }
        },
        || Err(anyhow!("element_showing (cached element) timed out")),
    )
}

/// Whether a snapshot-cached element is enabled right now, read from its own
/// state set ([`is_enabled_state`]). `Ok(None)` when the toolkit exposes no
/// state set.
pub(crate) fn element_enabled_ref(object_ref: &ObjectRef) -> Result<Option<bool>> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            match call(acc.get_state()).await {
                Some(Ok(state)) => Ok(Some(is_enabled_state(&state))),
                Some(Err(_)) => Ok(None),
                None => Err(anyhow!("cached element did not answer in time")),
            }
        },
        || Err(anyhow!("element_enabled (cached element) timed out")),
    )
}

#[cfg(test)]
mod at_point_rules_tests {
    use super::*;

    fn acts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn container_activation_never_bubbles() {
        // Nautilus: canvas item (no Action) under `layered pane "Icon View"`
        // [activate, menu]: the container is an ancestor -> not fired.
        assert_eq!(
            at_point_activation_index("layered pane", &acts(&["activate", "menu"]), false),
            None
        );
        for role in [
            "list",
            "table",
            "tree",
            "tree table",
            "icon view",
            "panel",
            "list box",
        ] {
            assert_eq!(
                at_point_activation_index(role, &acts(&["activate"]), false),
                None
            );
            // A click on the container's own empty area must not open its
            // current selection either.
            assert_eq!(
                at_point_activation_index(role, &acts(&["activate"]), true),
                None
            );
        }
        // A canvas is a surface: as an ancestor its activate is the
        // container's; as the deepest hit it is the widget itself.
        assert_eq!(
            at_point_activation_index("canvas", &acts(&["activate"]), false),
            None
        );
        assert_eq!(
            at_point_activation_index("canvas", &acts(&["activate"]), true),
            Some(0)
        );
    }

    #[test]
    fn top_level_frame_default_action_is_never_a_pixel_click() {
        // Chrome 151 on X11: the hit test over page content resolves only to
        // `frame "… - Google Chrome"` [doDefault]. Firing it changes nothing,
        // so it must not be reported as the click, as ancestor or deepest hit.
        for role in ["frame", "window", "application", "desktop frame"] {
            for deepest in [false, true] {
                assert_eq!(
                    at_point_activation_index(role, &acts(&["doDefault"]), deepest),
                    None,
                    "{role} deepest={deepest}"
                );
            }
        }
        // The page content itself remains actionable once exposed.
        assert_eq!(
            at_point_activation_index("push button", &acts(&["doDefault"]), true),
            Some(0)
        );
        // Its document is not: `doDefault` there dispatches no DOM click.
        for deepest in [false, true] {
            assert_eq!(
                at_point_activation_index("document web", &acts(&["doDefault"]), deepest),
                None
            );
        }
    }

    #[test]
    fn real_actuators_still_fire_from_any_depth() {
        assert_eq!(
            at_point_activation_index("push button", &acts(&["click"]), false),
            Some(0)
        );
        assert_eq!(
            at_point_activation_index("menu item", &acts(&["click"]), true),
            Some(0)
        );
        assert_eq!(
            at_point_activation_index("check box", &acts(&["check"]), true),
            Some(0)
        );
        // Non-activation verbs never fire, container or not.
        assert_eq!(
            at_point_activation_index("push button", &acts(&["buffer.delete-line"]), true),
            None
        );
    }
}
