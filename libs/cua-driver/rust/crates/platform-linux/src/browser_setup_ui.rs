// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exact Linux AT-SPI setup for Chromium existing-profile attachment.

use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use cua_driver_core::browser::{
    BrowserProduct, BrowserRefusal, BrowserRefusalCode, BrowserSetupDescriptor,
    EXISTING_PROFILE_SETUP_READY_TIMEOUT,
};

use crate::atspi::AtspiNode;
use crate::interaction::{with_setup_input, SetupInput};

fn field_equals(node: &AtspiNode, expected: &str) -> bool {
    [
        node.name.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.trim().eq_ignore_ascii_case(expected))
}

fn role_is(node: &AtspiNode, accepted: &[&str]) -> bool {
    let role = node.role.trim().to_ascii_lowercase();
    accepted.iter().any(|candidate| role == *candidate)
}

/// The browser's own editable fields: native (outside every web document),
/// actionable and enabled. Chromium localizes the omnibox name ("Address and
/// search bar", "Adress- und Suchleiste", ...), so the field is found by
/// structure, never by name.
fn native_fields(nodes: &[AtspiNode]) -> impl Iterator<Item = &AtspiNode> {
    nodes.iter().filter(|node| {
        !node.in_web_content
            && role_is(node, &["entry", "text"])
            && !node.actions.is_empty()
            && node.enabled != Some(false)
            && node.element_index.is_some()
    })
}

/// The URIs the rendered documents report through the AT-SPI Document
/// interface. Chromium reports the committed page's URL there in every
/// locale; unlike a title or an address field it names what is rendered.
fn document_uris(nodes: &[AtspiNode]) -> Vec<&str> {
    nodes
        .iter()
        .filter(|node| role_is(node, &["document web", "document frame"]))
        .filter_map(|node| node.document_uri.as_deref())
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
        .collect()
}

/// `Some(true)` when the one reported document URI is the setup page's,
/// `Some(false)` when the URIs name anything else, `None` when the browser
/// reports none and older evidence has to decide.
fn document_is_setup_page(
    nodes: &[AtspiNode],
    descriptor: &BrowserSetupDescriptor,
) -> Option<bool> {
    match document_uris(nodes).as_slice() {
        [] => None,
        [uri] => Some(uri.eq_ignore_ascii_case(descriptor.document_url)),
        _ => Some(false),
    }
}

fn setup_page_proven(
    nodes: &[AtspiNode],
    descriptor: &BrowserSetupDescriptor,
    trusted_navigation: bool,
) -> bool {
    let has_contradictory_address_bar = native_fields(nodes).any(|node| {
        node.value.as_deref().is_some_and(|value| {
            !value.trim().is_empty() && !value.trim().eq_ignore_ascii_case(descriptor.setup_url)
        })
    });
    let exact_url = native_fields(nodes).any(|node| omnibox_holds_setup_url(node, descriptor));
    let exact_heading = nodes.iter().any(|node| {
        role_is(node, &["heading", "section", "static"])
            && field_equals(node, descriptor.page_heading)
    });
    let exact_page = nodes.iter().any(|node| {
        role_is(node, &["document web", "document frame"])
            && descriptor
                .page_titles
                .iter()
                .any(|title| field_equals(node, title))
    });
    let exact_identity = match document_is_setup_page(nodes, descriptor) {
        Some(exact_document) => exact_document && !has_contradictory_address_bar,
        None => exact_url || (trusted_navigation && !has_contradictory_address_bar && exact_page),
    };
    exact_identity && exact_heading
}

fn exact_setup_checkbox<'a>(
    nodes: &'a [AtspiNode],
    descriptor: &BrowserSetupDescriptor,
    trusted_navigation: bool,
) -> Result<Option<&'a AtspiNode>, BrowserRefusal> {
    if !setup_page_proven(nodes, descriptor, trusted_navigation) {
        return Ok(None);
    }
    let matches = nodes
        .iter()
        .filter(|node| {
            role_is(node, &["check box", "checkbox"])
                && field_equals(node, descriptor.checkbox_label)
                && !node.actions.is_empty()
                && node.enabled != Some(false)
                && node.element_index.is_some()
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [node] => Ok(Some(*node)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "multiple exact remote-debugging checkboxes were exposed",
        )),
    }
}

fn setup_not_ready_message(descriptor: &BrowserSetupDescriptor) -> String {
    format!(
        "the exact {} remote-debugging setup page did not become ready; on Linux, existing-profile setup requires the browser's complete AT-SPI tree (turn the accessibility bus on and restart the browser, or launch it with --force-renderer-accessibility)",
        descriptor.product_name
    )
}

fn close_tab(pid: u32, window_id: u64) -> anyhow::Result<()> {
    with_setup_input(pid, window_id, |send| send(SetupInput::Ctrl("w")))
}

/// The exact address-and-search field of the approved window, or `None` while
/// the freshly created tab has not exposed one yet. More than one is refused:
/// the field is where the setup URL is about to be written, so the wrong pick
/// navigates a surface the caller never approved.
fn exact_omnibox<'a>(
    nodes: &'a [AtspiNode],
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<&'a AtspiNode>, BrowserRefusal> {
    let matches = native_fields(nodes).collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [node] => Ok(Some(*node)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{} exposed multiple exact address-and-search fields",
                descriptor.product_name
            ),
        )),
    }
}

/// Whether the omnibox currently holds exactly the fixed setup URL.
fn omnibox_holds_setup_url(node: &AtspiNode, descriptor: &BrowserSetupDescriptor) -> bool {
    node.value
        .as_deref()
        .or(node.name.as_deref())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(descriptor.setup_url))
}

/// Type the fixed address directly, then require the complete value in
/// the focused native address field before pressing Enter. A dropped colon
/// or slash must never turn an internal address into a web search.
fn enter_setup_url(
    descriptor: &BrowserSetupDescriptor,
    send: &dyn Fn(SetupInput<'_>) -> anyhow::Result<()>,
    mut await_field: impl FnMut(bool) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    send(SetupInput::Ctrl("t"))?;
    std::thread::sleep(Duration::from_millis(100));
    send(SetupInput::Ctrl("l"))?;
    await_field(false)?;
    send(SetupInput::Ctrl("a"))?;
    std::thread::sleep(Duration::from_millis(60));
    send(SetupInput::Text(descriptor.setup_url))?;
    await_field(true)?;
    send(SetupInput::Enter)
}

fn trusted_setup_navigation(
    pid: u32,
    window_id: u64,
    descriptor: &BrowserSetupDescriptor,
) -> anyhow::Result<()> {
    with_setup_input(pid, window_id, |send| {
        enter_setup_url(descriptor, send, |verify| {
            let deadline = Instant::now() + EXISTING_PROFILE_SETUP_READY_TIMEOUT;
            loop {
                let tree = window_scoped_tree(pid, window_id)
                    .map_err(|error| anyhow::anyhow!(error.message))?;
                if exact_omnibox(&tree.nodes, descriptor)
                    .map_err(|error| anyhow::anyhow!(error.message))?
                    .is_some_and(|field| {
                        field.focused == Some(true)
                            && (!verify || omnibox_holds_setup_url(field, descriptor))
                    })
                {
                    return Ok(());
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "could not verify the focused {} address field before navigation",
                    descriptor.product_name
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    })?;
    let deadline = Instant::now() + EXISTING_PROFILE_SETUP_READY_TIMEOUT;
    loop {
        let tree =
            window_scoped_tree(pid, window_id).map_err(|error| anyhow::anyhow!(error.message))?;
        let arrived = match document_is_setup_page(&tree.nodes, descriptor) {
            Some(exact_document) => exact_document,
            None => tree.nodes.iter().any(|node| {
                role_is(node, &["document web", "document frame"])
                    && descriptor
                        .page_titles
                        .iter()
                        .any(|title| field_equals(node, title))
            }),
        };
        if arrived {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let landed = tree
                .nodes
                .iter()
                .find(|node| role_is(node, &["document web", "document frame"]))
                .and_then(|node| node.name.clone())
                .unwrap_or_else(|| "no document".to_owned());
            anyhow::bail!(
                "the approved {} window did not reach its fixed setup page and is showing {:?}",
                descriptor.product_name,
                landed
            );
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Walk the target window's accessibility tree, refusing unless the snapshot is
/// provably confined to that one window.
///
/// AT-SPI publishes a single tree per process, so a browser showing several
/// windows exposes all of their controls together — including one "Allow remote
/// debugging for this browser instance" checkbox per open setup page. Matching a
/// control by label across that tree can therefore find a control the caller did
/// not name. Requiring proven window scope is what makes the exact-window
/// contract real rather than assumed.
fn window_scoped_tree(
    pid: u32,
    window_id: u64,
) -> Result<crate::atspi::AtspiTreeResult, BrowserRefusal> {
    let tree = crate::atspi::walk_tree(pid, window_id, None);
    if !tree.trusted {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "no trusted AT-SPI tree for the approved browser window; \
             the accessibility bus must be reachable to prove which window a control belongs to",
        ));
    }
    if !tree.window_scoped {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            format!(
                "could not prove which of pid {pid}'s accessibility top-levels renders window \
                 {window_id}, so a matched control cannot be attributed to the approved window; \
                 relaunch the browser with --remote-debugging-port to skip setup entirely"
            ),
        ));
    }
    Ok(tree)
}

pub struct SetupUiHandle {
    pid: u32,
    window_id: u64,
    descriptor: &'static BrowserSetupDescriptor,
    trusted_setup_navigation: bool,
    enable_attempted: bool,
    trusted_checkbox_fallback_attempted: bool,
    pub opened_setup_page: bool,
    pub enabled_remote_debugging: bool,
    pub focused_setup_address_field: bool,
    pub foregrounded_window: bool,
    pub injected_global_input: bool,
}

impl SetupUiHandle {
    fn rollback_remote_debugging(&mut self) -> bool {
        if !self.enabled_remote_debugging {
            return true;
        }
        let tree = crate::atspi::walk_tree(self.pid, self.window_id, None);
        let restored =
            exact_setup_checkbox(&tree.nodes, self.descriptor, self.trusted_setup_navigation)
                .ok()
                .flatten()
                .filter(|node| node.checked == Some(true) && node.element_index.is_some())
                .is_some_and(|node| {
                    crate::atspi::perform_action_walked(self.pid, self.window_id, node).is_ok()
                });
        if restored {
            self.enabled_remote_debugging = false;
        }
        restored
    }

    pub fn abort(mut self, error: BrowserRefusal) -> BrowserRefusal {
        let enabled_remote_debugging = self.enabled_remote_debugging;
        let restored_remote_debugging = self.rollback_remote_debugging();
        let opened_setup_page = self.opened_setup_page;
        let focused_setup_address_field = self.focused_setup_address_field;
        let foregrounded_window = self.foregrounded_window;
        let injected_global_input = self.injected_global_input;
        let closed_setup_page = self.close().unwrap_or(false);
        let mut error = error;
        let cause = error.detail.take();
        error.with_detail(serde_json::json!({
            "setup_side_effects": {
                "opened_setup_page": opened_setup_page,
                "closed_setup_page": closed_setup_page,
                "focused_setup_address_field": focused_setup_address_field,
                "enabled_remote_debugging": enabled_remote_debugging,
                "foregrounded_window": foregrounded_window,
                "injected_global_input": injected_global_input,
                "restored_remote_debugging": restored_remote_debugging,
            },
            "cause": cause,
        }))
    }

    pub fn close_for_success(mut self) -> Result<Option<bool>, BrowserRefusal> {
        if !self.opened_setup_page {
            return Ok(None);
        }
        let tree = crate::atspi::walk_tree(self.pid, self.window_id, None);
        if !setup_page_proven(&tree.nodes, self.descriptor, self.trusted_setup_navigation) {
            let error = BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the temporary setup page was no longer exact before cleanup",
            );
            return Err(self.abort(error));
        }
        if let Err(error) = close_tab(self.pid, self.window_id) {
            let error = BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!("could not close the exact temporary setup tab: {error}"),
            );
            return Err(self.abort(error));
        }
        self.opened_setup_page = false;
        Ok(Some(true))
    }

    pub fn close(self) -> Option<bool> {
        if !self.opened_setup_page {
            return None;
        }
        let tree = crate::atspi::walk_tree(self.pid, self.window_id, None);
        Some(
            setup_page_proven(&tree.nodes, self.descriptor, self.trusted_setup_navigation)
                && close_tab(self.pid, self.window_id).is_ok(),
        )
    }
}

type PendingSetupKey = (u32, u64);

fn pending_setups() -> &'static Mutex<HashMap<PendingSetupKey, SetupUiHandle>> {
    static PENDING: OnceLock<Mutex<HashMap<PendingSetupKey, SetupUiHandle>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn retain_pending(
    pid: u32,
    window_id: u64,
    handle: SetupUiHandle,
) -> Result<(), BrowserRefusal> {
    let mut pending = pending_setups().lock().unwrap();
    if pending.contains_key(&(pid, window_id)) {
        drop(pending);
        return Err(handle.abort(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            "another approved browser setup is already pending for this exact window",
        )));
    }
    pending.insert((pid, window_id), handle);
    Ok(())
}

pub fn commit_pending(pid: u32, window_id: u64) -> Result<bool, BrowserRefusal> {
    let handle = pending_setups()
        .lock()
        .unwrap()
        .remove(&(pid, window_id))
        .ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingStale,
                "the exact pending browser setup cleanup handle is missing",
            )
        })?;
    Ok(handle.close_for_success()?.unwrap_or(false))
}

pub fn abort_pending(pid: u32, window_id: u64, error: BrowserRefusal) -> BrowserRefusal {
    match pending_setups().lock().unwrap().remove(&(pid, window_id)) {
        Some(handle) => handle.abort(error),
        None => error.with_detail(serde_json::json!({
            "setup_cleanup": "the exact pending browser setup cleanup handle was missing"
        })),
    }
}

/// Navigate the exact window to its fixed setup page. The focus and key
/// delivery go through the shared foreground transaction, which niri supports.
fn open_setup_page(
    pid: u32,
    window_id: u64,
    descriptor: &'static BrowserSetupDescriptor,
) -> Result<SetupUiHandle, BrowserRefusal> {
    let handle = SetupUiHandle {
        pid,
        window_id,
        descriptor,
        trusted_setup_navigation: true,
        enable_attempted: false,
        trusted_checkbox_fallback_attempted: false,
        opened_setup_page: true,
        enabled_remote_debugging: false,
        focused_setup_address_field: true,
        foregrounded_window: true,
        injected_global_input: true,
    };
    if let Err(error) = trusted_setup_navigation(pid, window_id, descriptor) {
        return Err(handle.abort(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "could not navigate the exact {} window to its fixed setup page: {error}",
                descriptor.product_name
            ),
        )));
    }
    Ok(handle)
}

fn set_remote_debugging(
    pid: u32,
    window_id: u64,
    descriptor: &'static BrowserSetupDescriptor,
    desired_enabled: bool,
) -> Result<SetupUiHandle, BrowserRefusal> {
    let initial = window_scoped_tree(pid, window_id)?;
    let initial_checkbox = exact_setup_checkbox(&initial.nodes, descriptor, false)?;
    let mut handle = if initial_checkbox.is_some() {
        SetupUiHandle {
            pid,
            window_id,
            descriptor,
            trusted_setup_navigation: false,
            enable_attempted: false,
            trusted_checkbox_fallback_attempted: false,
            opened_setup_page: false,
            enabled_remote_debugging: false,
            focused_setup_address_field: false,
            foregrounded_window: false,
            injected_global_input: false,
        }
    } else {
        open_setup_page(pid, window_id, descriptor)?
    };

    let deadline = Instant::now() + EXISTING_PROFILE_SETUP_READY_TIMEOUT;
    loop {
        let tree = match window_scoped_tree(pid, window_id) {
            Ok(tree) => tree,
            Err(error) => return Err(handle.abort(error)),
        };
        match exact_setup_checkbox(&tree.nodes, descriptor, handle.trusted_setup_navigation) {
            Ok(Some(node)) => match node.checked {
                Some(state) if state == desired_enabled => {
                    if desired_enabled && handle.enable_attempted {
                        handle.enabled_remote_debugging = true;
                    } else if !desired_enabled {
                        handle.enabled_remote_debugging = false;
                    }
                    return Ok(handle);
                }
                Some(_) if !handle.enable_attempted => {
                    // A toggle that failed after it was sent may have
                    // switched remote debugging: read it back like a success,
                    // so a rollback knows what to restore.
                    if let Err(error) = crate::atspi::action_sent(
                        crate::atspi::perform_action_walked(pid, window_id, node),
                    ) {
                        return Err(handle.abort(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserWrongTargetRefused,
                            format!("the exact checkbox action failed: {error}"),
                        )));
                    }
                    handle.enable_attempted = true;
                }
                Some(_)
                    if descriptor.product == BrowserProduct::MicrosoftEdge
                        && !handle.trusted_checkbox_fallback_attempted =>
                {
                    handle.trusted_checkbox_fallback_attempted = true;
                    handle.foregrounded_window = true;
                    let trusted_navigation = handle.trusted_setup_navigation;
                    let clicked = with_setup_input(pid, window_id, |send| {
                        std::thread::sleep(Duration::from_millis(60));
                        let tree = crate::atspi::walk_tree(pid, window_id, None);
                        let checkbox = exact_setup_checkbox(
                            &tree.nodes,
                            descriptor,
                            trusted_navigation,
                        )
                        .map_err(|error| anyhow::anyhow!(error.message))?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "the exact Microsoft Edge remote-debugging checkbox became stale before the trusted click"
                            )
                        })?;
                        if checkbox.checked == Some(desired_enabled) {
                            return Ok(false);
                        }
                        if checkbox.checked != Some(!desired_enabled) {
                            anyhow::bail!(
                                "the exact Microsoft Edge remote-debugging checkbox had an unknown state before the trusted click"
                            );
                        }
                        let index = checkbox.element_index.expect("actionable checkbox index");
                        // The frame this walk recorded for the checkbox, not a
                        // lookup of its index in another snapshot.
                        let (x, y, width, height) = tree
                                .bounds
                                .iter()
                                .find(|(bounded, ..)| *bounded == index)
                                .map(|&(_, x, y, width, height)| (x, y, width, height))
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "the exact Microsoft Edge remote-debugging checkbox had no screen bounds"
                                    )
                                })?;
                        if width <= 1 || height <= 1 {
                            anyhow::bail!(
                                "the exact Microsoft Edge remote-debugging checkbox had empty screen bounds"
                            );
                        }
                        let center_x = x
                            .checked_add(i32::try_from(width / 2)?)
                            .ok_or_else(|| anyhow::anyhow!("checkbox center x overflowed"))?;
                        let center_y = y
                            .checked_add(i32::try_from(height / 2)?)
                            .ok_or_else(|| anyhow::anyhow!("checkbox center y overflowed"))?;
                        // AT-SPI screen bounds are logical. The desktop route
                        // consumes a point relative to the visible frame.
                        send(SetupInput::Click(center_x, center_y))?;
                        Ok(true)
                    });
                    match clicked {
                        Ok(injected) => handle.injected_global_input |= injected,
                        Err(error) => {
                            return Err(handle.abort(BrowserRefusal::new(
                                BrowserRefusalCode::BrowserWrongTargetRefused,
                                format!(
                                    "could not toggle the exact Microsoft Edge remote-debugging checkbox: {error}"
                                ),
                            )))
                        }
                    }
                }
                Some(_) => {}
                None => {
                    return Err(handle.abort(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        "AT-SPI did not expose the exact checkbox checked state",
                    )))
                }
            },
            Ok(None) => {}
            Err(error) => return Err(handle.abort(error)),
        }
        if Instant::now() >= deadline {
            return Err(handle.abort(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                setup_not_ready_message(descriptor),
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn enable(
    pid: u32,
    window_id: u64,
    descriptor: &'static BrowserSetupDescriptor,
) -> Result<SetupUiHandle, BrowserRefusal> {
    set_remote_debugging(pid, window_id, descriptor, true)
}

pub fn disable(
    pid: u32,
    window_id: u64,
    descriptor: &'static BrowserSetupDescriptor,
) -> Result<bool, BrowserRefusal> {
    let handle = set_remote_debugging(pid, window_id, descriptor, false)?;
    Ok(handle.close().unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::browser::{existing_profile_setup_descriptor, BrowserProduct};

    fn descriptor() -> &'static BrowserSetupDescriptor {
        existing_profile_setup_descriptor(BrowserProduct::GoogleChrome).unwrap()
    }

    fn node(role: &str, name: &str, value: Option<&str>, actions: &[&str]) -> AtspiNode {
        AtspiNode {
            element_index: (!actions.is_empty()).then_some(0),
            role: role.to_owned(),
            name: Some(name.to_owned()),
            value: value.map(str::to_owned),
            checked: None,
            enabled: None,
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: actions.iter().map(|value| (*value).to_owned()).collect(),
            element_key: 0,
            identity: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: None,
        }
    }

    #[test]
    fn checkbox_requires_exact_url_heading_and_unique_action() {
        let mut checkbox = node("check box", descriptor().checkbox_label, None, &["toggle"]);
        checkbox.checked = Some(false);
        let nodes = vec![
            node(
                "entry",
                "Address and search bar",
                Some(descriptor().setup_url),
                &["activate"],
            ),
            node("document web", descriptor().page_titles[0], None, &[]),
            node("heading", descriptor().page_heading, None, &[]),
            checkbox,
        ];
        assert_eq!(
            exact_setup_checkbox(&nodes, descriptor(), false)
                .unwrap()
                .unwrap()
                .checked,
            Some(false)
        );

        let titleless = vec![nodes[0].clone(), nodes[2].clone(), nodes[3].clone()];
        assert!(
            exact_setup_checkbox(&titleless, descriptor(), false)
                .unwrap()
                .is_some(),
            "an exact internal URL and heading prove products that omit the document title from AT-SPI"
        );

        let addressless = nodes[1..].to_vec();
        assert!(
            exact_setup_checkbox(&addressless, descriptor(), false)
                .unwrap()
                .is_none(),
            "page labels alone must not authorize a setup action"
        );
        assert!(
            exact_setup_checkbox(&addressless, descriptor(), true)
                .unwrap()
                .is_some(),
            "the exact compositor-routed fixed navigation may substitute for hidden browser chrome"
        );

        let mut redacted_address = nodes.clone();
        redacted_address[0].value = None;
        assert!(
            exact_setup_checkbox(&redacted_address, descriptor(), true)
                .unwrap()
                .is_some(),
            "an address control with a withheld value is not contradictory evidence"
        );

        let mut contradictory = nodes;
        contradictory[0].value = Some("https://example.test/spoof".to_owned());
        assert!(
            exact_setup_checkbox(&contradictory, descriptor(), true)
                .unwrap()
                .is_none(),
            "trusted navigation must not override a visible contradictory address bar"
        );
    }

    #[test]
    fn setup_never_submits_an_unverified_address() {
        for approved in [false, true] {
            let sent = std::cell::RefCell::new(Vec::new());
            let result = enter_setup_url(
                descriptor(),
                &|event| {
                    sent.borrow_mut().push(format!("{event:?}"));
                    Ok(())
                },
                |verify| {
                    anyhow::ensure!(!verify || approved, "partial address");
                    Ok(())
                },
            );
            let sent = sent.into_inner();
            assert_eq!(result.is_ok(), approved);
            let mut expected = vec![
                SetupInput::Ctrl("t"),
                SetupInput::Ctrl("l"),
                SetupInput::Ctrl("a"),
                SetupInput::Text(descriptor().setup_url),
            ];
            if approved {
                expected.push(SetupInput::Enter);
            }
            assert_eq!(
                sent,
                expected
                    .iter()
                    .map(|event| format!("{event:?}"))
                    .collect::<Vec<_>>()
            );
        }
    }

    /// The setup page as Chromium 156 exposed it under a German UI: the
    /// omnibox name is localized, while the internal page, its heading and
    /// its checkbox stay English and the document reports its URI.
    fn localized_setup_page(document_uri: &str, omnibox_value: Option<&str>) -> Vec<AtspiNode> {
        let mut document = node("document web", descriptor().page_titles[0], None, &[]);
        document.document_uri = Some(document_uri.to_owned());
        let mut checkbox = node("check box", descriptor().checkbox_label, None, &["check"]);
        checkbox.checked = Some(false);
        vec![
            node(
                "entry",
                "Adress- und Suchleiste",
                omnibox_value,
                &["activate"],
            ),
            document,
            node("heading", descriptor().page_heading, None, &[]),
            checkbox,
        ]
    }

    #[test]
    fn document_uri_proves_the_setup_page_behind_a_localized_omnibox() {
        let nodes = localized_setup_page(descriptor().setup_url, None);
        assert!(
            exact_setup_checkbox(&nodes, descriptor(), false)
                .unwrap()
                .is_some(),
            "the rendered document URI is exact evidence in any UI language"
        );
    }

    #[test]
    fn document_uri_of_another_page_overrides_trusted_navigation() {
        let nodes = localized_setup_page("https://example.test/inspect", None);
        assert!(
            exact_setup_checkbox(&nodes, descriptor(), true)
                .unwrap()
                .is_none(),
            "a committed navigation cannot outweigh the page the browser reports"
        );
        let mut two_documents = localized_setup_page(descriptor().setup_url, None);
        let mut other = node("document web", "other", None, &[]);
        other.document_uri = Some("https://example.test/".to_owned());
        two_documents.push(other);
        assert!(
            exact_setup_checkbox(&two_documents, descriptor(), true)
                .unwrap()
                .is_none(),
            "two rendered documents do not name one setup page"
        );
    }

    #[test]
    fn brave_setup_page_is_proven_by_the_chrome_scheme_document_uri() {
        // Brave 1.99 on Linux reports brave://inspect as a chrome:// document.
        let brave = existing_profile_setup_descriptor(BrowserProduct::Brave).unwrap();
        let nodes = localized_setup_page("chrome://inspect/#remote-debugging", None);
        assert!(exact_setup_checkbox(&nodes, brave, false)
            .unwrap()
            .is_some());
    }

    #[test]
    fn contradictory_localized_omnibox_refuses_an_exact_document_uri() {
        let nodes =
            localized_setup_page(descriptor().setup_url, Some("https://example.test/spoof"));
        assert!(exact_setup_checkbox(&nodes, descriptor(), true)
            .unwrap()
            .is_none());
    }

    #[test]
    fn localized_omnibox_is_found_by_structure() {
        let nodes = localized_setup_page(descriptor().setup_url, None);
        assert_eq!(
            exact_omnibox(&nodes, descriptor())
                .unwrap()
                .map(|node| node.role.as_str()),
            Some("entry")
        );
        let mut web_field = node("entry", "Adress- und Suchleiste", None, &["activate"]);
        web_field.in_web_content = true;
        assert!(
            exact_omnibox(&[web_field], descriptor()).unwrap().is_none(),
            "a page's own text field is never the omnibox"
        );
    }

    fn omnibox(value: Option<&str>) -> AtspiNode {
        node("entry", "Address and search bar", value, &["activate"])
    }

    #[test]
    fn omnibox_selection_is_exact_or_refused() {
        let nodes = vec![
            node("push button", "Reload", None, &["press"]),
            omnibox(Some("about:blank")),
        ];
        assert!(exact_omnibox(&nodes, descriptor()).unwrap().is_some());
        assert!(exact_omnibox(&nodes[..1], descriptor()).unwrap().is_none());

        // Two address fields means two candidate destinations; writing the
        // setup URL into a guess could navigate a surface nobody approved.
        let mut ambiguous = nodes;
        ambiguous.push(omnibox(None));
        assert!(exact_omnibox(&ambiguous, descriptor()).is_err());
    }

    /// The regression that motivated the rewrite: XTEST dropped characters and
    /// `chrome://inspect` reached the omnibox as `inspect`, which Chrome
    /// submitted as a search query. The read-back has to reject that before it
    /// is ever committed.
    #[test]
    fn partially_applied_setup_url_is_not_accepted() {
        assert!(!omnibox_holds_setup_url(
            &omnibox(Some("inspect")),
            descriptor()
        ));
        assert!(!omnibox_holds_setup_url(
            &omnibox(Some("chrome://inspect")),
            descriptor()
        ));
        assert!(!omnibox_holds_setup_url(&omnibox(None), descriptor()));
        assert!(!omnibox_holds_setup_url(
            &omnibox(Some("https://www.google.com/search?q=inspect")),
            descriptor()
        ));
    }

    #[test]
    fn fully_applied_setup_url_is_accepted() {
        assert!(omnibox_holds_setup_url(
            &omnibox(Some(descriptor().setup_url)),
            descriptor()
        ));
        // Chromium reports the omnibox value with surrounding whitespace on
        // some toolkit versions, and case is not significant in a scheme.
        assert!(omnibox_holds_setup_url(
            &omnibox(Some("  CHROME://inspect/#remote-debugging  ")),
            descriptor()
        ));
    }
}
