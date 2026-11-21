// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exact macOS setup for Chrome's per-instance remote-debugging toggle.

use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::browser::{
    BrowserProduct, BrowserRefusal, BrowserRefusalCode, BrowserSetupDescriptor,
    EXISTING_PROFILE_SETUP_READY_TIMEOUT,
};
use cua_driver_core::security_prompt::PromptInput;

use crate::ax::bindings::{
    copy_binary_attr, copy_string_attr, element_screen_center, focused_element_of_pid,
    kAXErrorSuccess, perform_action, set_bool_attr_true, set_string_attr, AXUIElementRef,
};
use crate::ax::tree::{
    walk_native_chrome_bounded, walk_tree, AXNode, TreeWalkResult, DEFAULT_MAX_ELEMENTS,
};

/// Products whose remote-debugging checkbox can ignore AXPress, so a single
/// foreground-assisted click on the exact control is allowed as a fallback.
fn uses_trusted_checkbox_fallback(product: BrowserProduct) -> bool {
    matches!(
        product,
        BrowserProduct::MicrosoftEdge | BrowserProduct::Brave
    )
}

/// How long one setup step waits for the browser's accessibility tree to
/// show its effect (a new tab, an omnibox suggestion, a checkbox rollback).
/// Each wait polls and returns as soon as the change appears, so this only
/// bounds slow browsers: with ~40 tabs open, Brave took about 2.8 s to expose
/// a new tab, past the previous 2 s limit.
const SETUP_UI_UPDATE_TIMEOUT: Duration = Duration::from_secs(8);

/// The whole of one `set_remote_debugging` run: opening the setup page, waiting
/// for its checkbox and for each other step share this one budget, so the
/// steps' own limits cannot add up (8 + 8 + 12 s). It stays well under the
/// daemon's 30 s runtime shutdown timeout even with the rollback wait that an
/// aborted setup then spends ([`SETUP_UI_UPDATE_TIMEOUT`]).
const SETUP_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);

/// One deadline shared by every wait in a setup run.
#[derive(Clone, Copy)]
struct SetupDeadline {
    overall: Instant,
}

impl SetupDeadline {
    fn start() -> Self {
        Self {
            overall: Instant::now() + SETUP_TOTAL_TIMEOUT,
        }
    }

    /// The deadline for one step that may wait up to `cap`, never past the
    /// shared deadline.
    fn step(&self, cap: Duration) -> Instant {
        step_deadline(self.overall, Instant::now(), cap)
    }
}

fn step_deadline(overall: Instant, now: Instant, cap: Duration) -> Instant {
    (now + cap).min(overall)
}

fn field_equals(node: &AXNode, expected: &str) -> bool {
    [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
        node.help.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.trim().eq_ignore_ascii_case(expected))
}

/// Whether a native tab's accessible name belongs to the page titled
/// `title`. Chromium names a tab after its page and can later append
/// ` - <status>` segments, such as a memory-usage readout, once the tab has
/// loaded. Those segments are appended asynchronously, so an exact-name
/// proof that passed at first stops matching a few seconds later (#4121).
/// Only that separator-delimited suffix is accepted, never a prefix or an
/// arbitrary substring.
fn tab_name_matches_title(node: &AXNode, title: &str) -> bool {
    let title = title.trim();
    if title.is_empty() {
        return false;
    }
    [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
        node.help.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .any(|name| {
        name.eq_ignore_ascii_case(title)
            || name
                .get(..title.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(title))
                && name[title.len()..].starts_with(" - ")
    })
}

/// How long the omnibox may take to apply queued setup keystrokes.
const TYPED_URL_SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Poll `read` until it returns exactly `expected` (trimmed, ASCII
/// case-insensitive) or `timeout` elapses. On timeout, returns the last value
/// observed so the refusal can say how far the field got.
fn await_exact_value(
    mut read: impl FnMut() -> Option<String>,
    expected: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<(), Option<String>> {
    let deadline = Instant::now() + timeout;
    loop {
        let value = read();
        if value
            .as_deref()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(value);
        }
        std::thread::sleep(poll);
    }
}

fn has_action(node: &AXNode, action: &str) -> bool {
    node.actions.iter().any(|value| value == action)
}

fn release_actionable_nodes(nodes: &[AXNode]) {
    for node in nodes.iter().filter(|node| node.element_index.is_some()) {
        unsafe { CFRelease(node.element_ptr as CFTypeRef) };
    }
}

// Keep the first occurrence and its tree position for scoped child lookups.
fn distinct_elements<'a>(
    nodes: impl IntoIterator<Item = (usize, &'a AXNode)>,
    same_element: impl Fn(usize, usize) -> bool,
) -> Vec<(usize, &'a AXNode)> {
    let mut distinct: Vec<(usize, &AXNode)> = Vec::new();
    for (index, node) in nodes {
        // Only nodes with an element_index hold a retained AXUIElementRef; the
        // walker releases every other pointer, so comparing those (by CFEqual
        // or by address, which may be reused) is unsound. They stay distinct,
        // which keeps the ambiguity refusal fail-closed.
        if !distinct.iter().any(|(_, prior)| {
            prior.element_index.is_some()
                && node.element_index.is_some()
                && (prior.element_ptr == node.element_ptr
                    || same_element(prior.element_ptr, node.element_ptr))
        }) {
            distinct.push((index, node));
        }
    }
    distinct
}

fn unique_actionable(
    nodes: &[AXNode],
    role: &str,
    label: &str,
    action: &str,
) -> Result<Option<usize>, BrowserRefusal> {
    let matches = distinct_elements(
        nodes.iter().enumerate().filter(|(_, node)| {
            node.role == role && field_equals(node, label) && has_action(node, action)
        }),
        is_same_element,
    );
    match matches.as_slice() {
        [] => Ok(None),
        [(_, node)] => Ok(Some(node.element_ptr)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!("multiple exact {role} controls matched {label:?}"),
        )),
    }
}

/// The window's native text fields that accept `AXPress`. A localized Chrome
/// names its address field in the UI language ("地址和搜索栏"), so when it is
/// the only one of these, it is the address field. Page fields are web content.
fn native_pressable_fields(nodes: &[AXNode]) -> Vec<(usize, &AXNode)> {
    distinct_elements(
        nodes.iter().enumerate().filter(|(_, node)| {
            node.role == "AXTextField" && !node.in_web_content && has_action(node, "AXPress")
        }),
        is_same_element,
    )
}

/// The address fields holding the exact setup URL. Chrome names the field
/// "Address and search bar", but a localized Chrome names it in the UI
/// language ("地址和搜索栏"), so an unlabelled field counts only when it is the
/// window's one native pressable text field, the field [`unique_omnibox`]
/// presses. A find bar or other native field open beside it leaves only a
/// labelled field, or none.
fn setup_url_omniboxes<'a>(
    nodes: &'a [AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> Vec<(usize, &'a AXNode)> {
    let sole_field = match native_pressable_fields(nodes).as_slice() {
        [(index, _)] => Some(*index),
        _ => None,
    };
    distinct_elements(
        nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.role == "AXTextField" && !node.in_web_content),
        is_same_element,
    )
    .into_iter()
    .filter(|(index, node)| {
        (sole_field == Some(*index) || field_equals(node, "Address and search bar"))
            && node
                .value
                .as_deref()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case(descriptor.setup_url))
    })
    .collect()
}

fn omnibox_reads_setup_url(nodes: &[AXNode], descriptor: &BrowserSetupDescriptor) -> bool {
    !setup_url_omniboxes(nodes, descriptor).is_empty()
}

fn initial_setup_tree(
    pid: i32,
    window_id: u32,
    descriptor: &BrowserSetupDescriptor,
) -> TreeWalkResult {
    let native = walk_native_chrome_bounded(pid, window_id, DEFAULT_MAX_ELEMENTS);
    if !omnibox_reads_setup_url(&native.nodes, descriptor) {
        return native;
    }
    release_actionable_nodes(&native.nodes);
    walk_tree(pid, Some(window_id), None)
}

/// Dia's AppleScript id for the one AX window in `nodes` (`bigBrowserWindow_<id>`).
fn dia_window_id(nodes: &[AXNode]) -> Option<String> {
    let ids = nodes
        .iter()
        .filter(|node| node.role == "AXWindow")
        .filter_map(|node| {
            node.identifier
                .as_deref()?
                .strip_prefix("bigBrowserWindow_")
        })
        .collect::<Vec<_>>();
    match ids.as_slice() {
        [id] if is_dia_id(id) => Some((*id).to_owned()),
        _ => None,
    }
}

// Ids are interpolated into AppleScript, so only UUID characters are accepted.
fn is_dia_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

enum DiaScriptError {
    /// macOS Automation consent for controlling Dia is missing or denied.
    NotAuthorized,
    Failed,
}

/// Run AppleScript against Dia, bounded so a pending Automation consent prompt
/// or a hung Dia cannot stall setup.
fn dia_script(lines: &[String]) -> Result<String, DiaScriptError> {
    const DIA_SCRIPT_TIMEOUT: Duration = Duration::from_secs(5);
    let mut command = std::process::Command::new("/usr/bin/osascript");
    for line in lines {
        command.arg("-e").arg(line);
    }
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|_| DiaScriptError::Failed)?;
    let deadline = Instant::now() + DIA_SCRIPT_TIMEOUT;
    while child
        .try_wait()
        .map_err(|_| DiaScriptError::Failed)?
        .is_none()
    {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DiaScriptError::Failed);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child
        .wait_with_output()
        .map_err(|_| DiaScriptError::Failed)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    // errAEEventNotPermitted: the user has not allowed controlling Dia.
    if String::from_utf8_lossy(&output.stderr).contains("-1743") {
        return Err(DiaScriptError::NotAuthorized);
    }
    Err(DiaScriptError::Failed)
}

fn dia_window_script(window: &str, body: &str) -> Result<String, DiaScriptError> {
    let lines = std::iter::once(format!(
        "tell application id \"company.thebrowser.dia\" to tell window id \"{window}\""
    ))
    .chain(body.lines().map(str::to_owned))
    .chain(std::iter::once("end tell".to_owned()))
    .collect::<Vec<_>>();
    dia_script(&lines)
}

/// `(tab id, URL)` of the active tab in the exact Dia window.
fn dia_active_tab(window: &str) -> Option<(String, String)> {
    let out = dia_window_script(
        window,
        "return (id of active tab) & linefeed & (URL of active tab)",
    )
    .ok()?;
    let (id, url) = out.split_once('\n')?;
    is_dia_id(id).then(|| (id.to_owned(), url.trim().to_owned()))
}

fn dia_reads_setup_url(nodes: &[AXNode], descriptor: &BrowserSetupDescriptor) -> bool {
    dia_window_id(nodes)
        .and_then(|window| dia_active_tab(&window))
        .is_some_and(|(_, url)| url.eq_ignore_ascii_case(descriptor.setup_url))
}

fn close_dia_tab(window: &str, tab: &str) -> bool {
    dia_window_script(window, &format!("close tab id \"{tab}\"")).is_ok()
}

/// Dia's checkbox exposes neither AXPress nor a checked value, so its state is
/// read from the listener it controls: the port named by the DevToolsActivePort
/// file in the user-data root Dia's argv attests, listening and owned by Dia's
/// pid. `None` means the state cannot be read, which is never taken as off.
fn dia_remote_debugging_on(pid: i32) -> Option<bool> {
    let dir = super::platform::attested_user_data_dir(i64::from(pid), BrowserProduct::Dia, false)
        .ok()??;
    let text = match std::fs::read_to_string(dir.join("DevToolsActivePort")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    let (port, _) = cua_driver_core::browser::parse_devtools_active_port(&text)?;
    // Not `-t`: it hides lsof's warnings, and a probe with warnings proves nothing.
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-a", "-n", "-P", "-iTCP", "-sTCP:LISTEN", "-Fn"])
        .arg(format!("-p{pid}"))
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    listener_state(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        port,
    )
}

/// Whether one pid's `lsof -Fn` listener listing shows a loopback listener on
/// `port`. Only a clean answer counts: exit 0 without warnings, or exit 1 with
/// no output at all when the pid has no listener. Anything else is unknown.
fn listener_state(exit_code: Option<i32>, listing: &str, errors: &str, port: u16) -> Option<bool> {
    if !errors.trim().is_empty() {
        return None;
    }
    match exit_code {
        Some(0) => Some(super::platform::parse_loopback_lsof_ports(listing).contains(&port)),
        Some(1) if listing.trim().is_empty() => Some(false),
        _ => None,
    }
}

/// Bring the approved window in front, confirm it stayed there, resolve the
/// screen point, click it, and hand the user's app back. `target` proves and
/// locates the exact control; it runs again after the cursor warp settles,
/// immediately before the mouse-down, and must give the same point. Returns
/// whether the foreground assist ran.
fn foreground_click(
    pid: i32,
    window_id: u32,
    lost_foreground: &'static str,
    target: impl Fn() -> anyhow::Result<(f64, f64)>,
) -> anyhow::Result<bool> {
    crate::input::skylight::with_foreground_assist(pid, window_id, || {
        std::thread::sleep(Duration::from_millis(60));
        let (x, y) = target()?;
        // `target` may block, so the foreground and the window under the
        // point are checked after it, each time.
        let approved_target = |recheck: bool| {
            if recheck {
                let (again_x, again_y) = target()?;
                if (again_x - x).abs() > 1.0 || (again_y - y).abs() > 1.0 {
                    anyhow::bail!("the setup control moved before the click");
                }
            }
            if crate::apps::frontmost_pid() != Some(pid) {
                anyhow::bail!(lost_foreground);
            }
            if crate::windows::topmost_window_at(x, y) != Some(window_id) {
                anyhow::bail!("the click point was not over the approved browser window");
            }
            Ok(())
        };
        approved_target(false)?;
        crate::input::mouse::click_at_xy_desktop_preserving_cursor(
            PromptInput::Refuse,
            x,
            y,
            &|| approved_target(true),
        )?;
        std::thread::sleep(Duration::from_millis(60));
        Ok(())
    })
}

/// Click the exact Dia checkbox with the window in front; the user's app is
/// brought back afterwards. The setup tab and the checkbox position are
/// re-read in front, immediately before the click.
fn click_dia_checkbox(
    pid: i32,
    window_id: u32,
    nodes: &[AXNode],
    element: usize,
    tab: Option<&(String, String)>,
    descriptor: &BrowserSetupDescriptor,
) -> Result<(), BrowserRefusal> {
    // A setup page that was already open has no tab of ours; its window still
    // has to show the setup URL in its active tab.
    let window = tab
        .map(|(window, _)| window.clone())
        .or_else(|| dia_window_id(nodes));
    foreground_click(
        pid,
        window_id,
        "Dia lost foreground before the setup click",
        || {
            let still_setup_tab = window.as_deref().is_some_and(|window| {
                dia_active_tab(window).is_some_and(|(active, url)| {
                    tab.is_none_or(|(_, tab)| &active == tab)
                        && url.eq_ignore_ascii_case(descriptor.setup_url)
                })
            });
            if !still_setup_tab {
                anyhow::bail!("the exact Dia setup tab was no longer active");
            }
            unsafe { element_screen_center(element as AXUIElementRef) }.ok_or_else(|| {
                anyhow::anyhow!(
                    "the exact Dia remote-debugging checkbox had no stable screen center"
                )
            })
        },
    )
    .and_then(|fronted| {
        fronted
            .then_some(())
            .ok_or_else(|| anyhow::anyhow!("the bounded Dia foreground assist was unavailable"))
    })
    .map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!("could not click the exact Dia remote-debugging checkbox: {error}"),
        )
    })
}

/// Open the setup page in a new tab of the exact Dia window and wait until
/// that exact tab is active on the setup URL. Returns `(window id, tab id)`
/// for the close; on failure the tab it created is closed.
fn open_dia_setup_tab(
    nodes: &[AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> Result<(String, String), BrowserRefusal> {
    let window = dia_window_id(nodes).ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "Dia did not expose exactly one scriptable window",
        )
    })?;
    let made = dia_window_script(
        &window,
        &format!(
            "set setupTab to make new tab with properties {{URL:\"{}\"}}\nreturn id of setupTab",
            descriptor.setup_url
        ),
    );
    let tab = match made {
        Ok(tab) if is_dia_id(&tab) => tab,
        other => {
            let message = if matches!(other, Err(DiaScriptError::NotAuthorized)) {
                "macOS has not allowed Cua Driver to control Dia; allow it in System Settings > Privacy & Security > Automation"
            } else {
                "Dia refused to open the setup tab through AppleScript"
            };
            return Err(
                BrowserRefusal::new(BrowserRefusalCode::BrowserRouteUnavailable, message)
                    .with_detail(serde_json::json!({
                        "setup_side_effects": {
                            "opened_setup_page": "unknown",
                            "closed_setup_page": false,
                            "enabled_remote_debugging": false,
                        }
                    })),
            );
        }
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let shown = dia_active_tab(&window).is_some_and(|(active, url)| {
            active == tab && url.eq_ignore_ascii_case(descriptor.setup_url)
        });
        if shown {
            return Ok((window, tab));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let closed = close_dia_tab(&window, &tab);
    Err(BrowserRefusal::new(
        BrowserRefusalCode::BrowserWrongTargetRefused,
        "Dia did not show the new setup tab as its active tab",
    )
    .with_detail(serde_json::json!({
        "setup_side_effects": {
            "opened_setup_page": true,
            "closed_setup_page": closed,
            "enabled_remote_debugging": false,
        }
    })))
}

fn setup_page_proven(nodes: &[AXNode], descriptor: &BrowserSetupDescriptor) -> bool {
    let exact_url = if descriptor.product == BrowserProduct::Dia {
        dia_reads_setup_url(nodes, descriptor)
    } else {
        setup_url_omniboxes(nodes, descriptor).len() == 1
    };
    let exact_page = nodes.iter().any(|node| {
        node.role == "AXWebArea"
            && descriptor
                .page_titles
                .iter()
                .any(|title| field_equals(node, title))
    });
    let exact_heading = nodes
        .iter()
        .any(|node| node.role == "AXHeading" && field_equals(node, descriptor.page_heading));
    exact_url && exact_page && exact_heading
}

fn native_setup_page_proven(nodes: &[AXNode], descriptor: &BrowserSetupDescriptor) -> bool {
    let exact_urls = setup_url_omniboxes(nodes, descriptor).len();
    let exact_selected_tabs = distinct_elements(
        nodes.iter().enumerate().filter(|(_, node)| {
            node.role == "AXRadioButton"
                && node.selected == Some(true)
                && descriptor
                    .page_titles
                    .iter()
                    .any(|title| tab_name_matches_title(node, title))
        }),
        is_same_element,
    )
    .len();
    let omnibox_popup_open = nodes
        .iter()
        .any(|node| node.role == "AXWebArea" && field_equals(node, "Omnibox Popup"));
    exact_urls == 1 && exact_selected_tabs == 1 && !omnibox_popup_open
}

fn native_setup_page_committed(
    pid: i32,
    nodes: &[AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> bool {
    if !native_setup_page_proven(nodes, descriptor) {
        return false;
    }
    let exact_omnibox = setup_url_omniboxes(nodes, descriptor)
        .into_iter()
        .find(|(_, node)| node.element_index.is_some());
    let Some((_, exact_omnibox)) = exact_omnibox else {
        return false;
    };
    let focused = unsafe { focused_element_of_pid(pid) };
    let omnibox_focused = focused.is_some_and(|element| {
        let matches = is_same_element(element as usize, exact_omnibox.element_ptr);
        unsafe { CFRelease(element as CFTypeRef) };
        matches
    });
    // After background typing the omnibox keeps AX focus with the committed
    // URL and no popup (both proven above); that is not an active edit.
    !omnibox_focused || super::platform::guarded_attach_active()
}

fn exact_setup_checkbox(
    tree: &TreeWalkResult,
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<usize>, BrowserRefusal> {
    if tree.truncated {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s setup accessibility proof was truncated",
                descriptor.product_name
            ),
        ));
    }
    let nodes = &tree.nodes;
    if !setup_page_proven(nodes, descriptor) {
        return Ok(None);
    }
    // Dia's checkbox has no AXPress; it is clicked, so require what it exposes.
    let action = if descriptor.product == BrowserProduct::Dia {
        "AXScrollToVisible"
    } else {
        "AXPress"
    };
    unique_actionable(nodes, "AXCheckBox", descriptor.checkbox_label, action)
}

fn unique_omnibox(
    nodes: &[AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> Result<usize, BrowserRefusal> {
    if let Some(element) =
        unique_actionable(nodes, "AXTextField", "Address and search bar", "AXPress")?
    {
        return Ok(element);
    }
    match native_pressable_fields(nodes).as_slice() {
        [(_, node)] => Ok(node.element_ptr),
        [] => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the approved {} window has no exact address-and-search field",
                descriptor.product_name
            ),
        )),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the approved {} window exposed multiple native address fields",
                descriptor.product_name
            ),
        )),
    }
}

fn is_exact_setup_suggestion(value: &str, setup_url: &str) -> bool {
    let value = value.trim();
    value.eq_ignore_ascii_case(setup_url)
        || value.strip_prefix(setup_url).is_some_and(|suffix| {
            suffix.eq_ignore_ascii_case(", press Tab then Enter to Remove Suggestion.")
        })
}

fn node_is_exact_setup_suggestion(node: &AXNode, setup_url: &str) -> bool {
    [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
        node.help.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| is_exact_setup_suggestion(value, setup_url))
}

fn exact_omnibox_suggestion(
    nodes: &[AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<usize>, BrowserRefusal> {
    let omniboxes = setup_url_omniboxes(nodes, descriptor).len();
    match omniboxes {
        0 => return Ok(None),
        1 => {}
        _ => {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "{} exposed multiple exact address fields containing the setup URL",
                    descriptor.product_name
                ),
            ))
        }
    }
    let popups = distinct_elements(
        nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.role == "AXWebArea" && field_equals(node, "Omnibox Popup")),
        is_same_element,
    );
    let (popup_index, popup) = match popups.as_slice() {
        [] => return Ok(None),
        [(index, popup)] => (*index, *popup),
        _ => {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "{} exposed multiple exact omnibox suggestion popups",
                    descriptor.product_name
                ),
            ))
        }
    };
    let end = nodes
        .iter()
        .enumerate()
        .skip(popup_index + 1)
        .find(|(_, node)| node.depth <= popup.depth)
        .map_or(nodes.len(), |(index, _)| index);
    let matches = distinct_elements(
        nodes[popup_index + 1..end]
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.role == "AXMenuItem"
                    && node_is_exact_setup_suggestion(node, descriptor.setup_url)
                    && has_action(node, "AXPress")
            }),
        is_same_element,
    );
    match matches.as_slice() {
        [] => Ok(None),
        [(_, node)] => Ok(Some(node.element_ptr)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{} exposed multiple exact setup URL suggestions",
                descriptor.product_name
            ),
        )),
    }
}

fn same_span(left: f64, right: f64) -> bool {
    (left - right).abs() < 1.0
}

/// A localized Chrome names the new-tab control in the UI language
/// ("新标签页"), so when no exact English label matches, identify it by
/// structure: the one native pressable `AXButton` that is not inside a tab and
/// spans exactly the tab strip's row (the top and height of the topmost row of
/// native tabs). Tabbed bubbles such as Translate's sit below the toolbar, so
/// their tabs never form that row. Window buttons and each tab's close button
/// are shorter than the strip, and the close buttons sit inside their tab.
/// Horizontal position is not used: Chrome overlaps the control with the last
/// tab. `Ok(None)` means no candidate; more than one refuses.
fn structural_new_tab_button(
    nodes: &[AXNode],
    same_element: impl Fn(usize, usize) -> bool,
) -> Result<Option<usize>, BrowserRefusal> {
    let is_tab = |node: &AXNode| node.role == "AXRadioButton" && !node.in_web_content;
    let tab_frames = nodes
        .iter()
        .filter(|node| is_tab(node))
        .filter_map(|node| node.frame)
        .collect::<Vec<_>>();
    if tab_frames
        .iter()
        .any(|frame| frame.iter().any(|value| !value.is_finite()))
    {
        return Ok(None);
    }
    let Some(top) = tab_frames
        .iter()
        .map(|frame| frame[1])
        .min_by(f64::total_cmp)
    else {
        return Ok(None);
    };
    let row = tab_frames
        .iter()
        .filter(|frame| same_span(frame[1], top))
        .collect::<Vec<_>>();
    let Some(&&strip) = row.first() else {
        return Ok(None);
    };
    if row.iter().any(|frame| !same_span(frame[3], strip[3])) {
        return Ok(None);
    }
    // Walk every indexed ancestor: a tab may wrap its controls in a group.
    // A chain longer than the tree is malformed and counts as inside a tab,
    // which drops the candidate.
    let inside_tab = |node: &AXNode| {
        let mut parent = node.parent_element_index;
        for _ in 0..nodes.len() {
            let Some(index) = parent else {
                return false;
            };
            let Some(ancestor) = nodes
                .iter()
                .find(|candidate| candidate.element_index == Some(index))
            else {
                return false;
            };
            if is_tab(ancestor) {
                return true;
            }
            parent = ancestor.parent_element_index;
        }
        true
    };
    let matches = distinct_elements(
        nodes.iter().enumerate().filter(|(_, node)| {
            node.role == "AXButton"
                && !node.in_web_content
                && has_action(node, "AXPress")
                && !inside_tab(node)
                && node.frame.is_some_and(|frame| {
                    frame[2] > 0.0 && same_span(frame[1], strip[1]) && same_span(frame[3], strip[3])
                })
        }),
        same_element,
    );
    match matches.as_slice() {
        [] => Ok(None),
        [(_, node)] => Ok(Some(node.element_ptr)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "multiple native buttons span the tab strip row",
        )),
    }
}

fn new_tab_button(
    nodes: &[AXNode],
    descriptor: &BrowserSetupDescriptor,
) -> Result<usize, BrowserRefusal> {
    if let Some(element) = unique_actionable(nodes, "AXButton", "New Tab", "AXPress")? {
        return Ok(element);
    }
    structural_new_tab_button(nodes, is_same_element)?.ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the approved {} window has no exact New Tab button",
                descriptor.product_name
            ),
        )
    })
}

/// Set while [`with_background_key_window`] runs: the browser window is key
/// inside the browser on purpose, so the self-activation guard must not hand
/// key focus back to the user's window in the middle of it.
pub(crate) static BACKGROUND_KEY_TURN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Run `body` with the approved browser window made key inside the browser
/// only: a focus record goes to that window and none to the user's front app,
/// so the browser is neither activated nor raised and the user's window keeps
/// key status. Keyboard events posted to the browser's pid then reach its
/// focused control. Used only under the guarded background attach.
fn with_background_key_window<T>(pid: i32, window_id: u32, body: impl FnOnce() -> T) -> T {
    BACKGROUND_KEY_TURN.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::input::mouse::prepare_background_pixel_click(pid, window_id);
    let result = body();
    BACKGROUND_KEY_TURN.store(false, std::sync::atomic::Ordering::SeqCst);
    result
}

fn is_same_element(left: usize, right: usize) -> bool {
    unsafe { CFEqual(left as CFTypeRef, right as CFTypeRef) != 0 }
}

fn select_new_tab_close_button(
    before: &[AXNode],
    after: &[AXNode],
    same_element: impl Fn(usize, usize) -> bool,
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<usize>, BrowserRefusal> {
    let prior_tabs = before
        .iter()
        .filter(|node| node.role == "AXRadioButton" && node.element_index.is_some())
        .map(|node| node.element_ptr)
        .collect::<Vec<_>>();
    // `before` may be a native-only walk while `after` includes the page, so
    // page radio buttons must never pass for a new tab or its controls.
    let new_tabs = distinct_elements(
        after.iter().enumerate().filter(|(_, node)| {
            node.role == "AXRadioButton"
                && !node.in_web_content
                && node.element_index.is_some()
                && !prior_tabs
                    .iter()
                    .any(|prior| same_element(*prior, node.element_ptr))
        }),
        &same_element,
    );
    let (tab_index, tab) = match new_tabs.as_slice() {
        [(index, tab)] => (*index, *tab),
        [] => return Ok(None),
        _ => {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "{} exposed multiple new tab candidates",
                    descriptor.product_name
                ),
            ))
        }
    };
    let end = after
        .iter()
        .enumerate()
        .skip(tab_index + 1)
        .find(|(_, node)| node.depth <= tab.depth)
        .map_or(after.len(), |(index, _)| index);
    let tab_buttons = || {
        after[tab_index + 1..end]
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.role == "AXButton" && !node.in_web_content && has_action(node, "AXPress")
            })
    };
    let mut close_buttons = distinct_elements(
        tab_buttons().filter(|(_, node)| {
            descriptor
                .tab_close_labels
                .iter()
                .any(|label| field_equals(node, label))
        }),
        &same_element,
    );
    if close_buttons.is_empty() {
        // A localized Chrome names the control in the UI language ("关闭").
        // The tab was proven new above, and a fresh tab holds one pressable
        // button, its close control; any other count refuses.
        close_buttons = distinct_elements(tab_buttons(), &same_element);
    }
    match close_buttons.as_slice() {
        [(_, node)] => Ok(Some(node.element_ptr)),
        [] => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the newly created {} tab has no exact Close button",
                descriptor.product_name
            ),
        )),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the newly created {} tab has multiple Close buttons",
                descriptor.product_name
            ),
        )),
    }
}

/// `Ok(None)` while the post-press walk is truncated: a partial tree can hide
/// a second button in the new tab, so its count proves nothing.
fn new_tab_close_button(
    before: &[AXNode],
    after: &TreeWalkResult,
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<usize>, BrowserRefusal> {
    if after.truncated {
        return Ok(None);
    }
    let element = select_new_tab_close_button(before, &after.nodes, is_same_element, descriptor)?;
    if let Some(element) = element {
        unsafe { CFRetain(element as CFTypeRef) };
    }
    Ok(element)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckboxState {
    Off,
    On,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PixelCheckbox {
    screen_x: f64,
    screen_y: f64,
    window_local_x: f64,
    window_local_y: f64,
    window_frame: [f64; 4],
    state: CheckboxState,
}

impl PixelCheckbox {
    fn same_control_as(self, other: Self, tolerance: f64) -> bool {
        (self.window_local_x - other.window_local_x).abs() <= tolerance
            && (self.window_local_y - other.window_local_y).abs() <= tolerance
            && frames_agree(self.window_frame, other.window_frame, tolerance)
    }
}

/// A system prompt, such as macOS's local-network consent alert, can take key
/// focus at the moment the bounded setup click lands and swallow it. Retry the
/// same proven control a bounded number of times, only after the previous click
/// had time to flip it, so a delivered click is never repeated into a toggle.
const PIXEL_CHECKBOX_MAX_ATTEMPTS: u8 = 3;
const PIXEL_CHECKBOX_RETRY_SETTLE: Duration = Duration::from_millis(1500);

fn pixel_checkbox_click_allowed(
    attempts: u8,
    last_attempt: Option<Instant>,
    now: Instant,
    original: Option<PixelCheckbox>,
    observed: PixelCheckbox,
) -> bool {
    attempts < PIXEL_CHECKBOX_MAX_ATTEMPTS
        && last_attempt.is_none_or(|last| now.duration_since(last) >= PIXEL_CHECKBOX_RETRY_SETTLE)
        && original.is_none_or(|original| original.same_control_as(observed, 3.0))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SetupGeometry {
    search: (u32, u32, u32, u32),
    scale_x: f64,
    scale_y: f64,
}

fn frames_agree(left: [f64; 4], right: [f64; 4], tolerance: f64) -> bool {
    left.into_iter()
        .zip(right)
        .all(|(left, right)| (left - right).abs() <= tolerance)
}

fn setup_geometry(
    window_frame: [f64; 4],
    omnibox_frame: [f64; 4],
    screenshot_size: (u32, u32),
) -> Result<SetupGeometry, &'static str> {
    if !window_frame.into_iter().all(f64::is_finite)
        || !omnibox_frame.into_iter().all(f64::is_finite)
        || window_frame[2] <= 0.0
        || window_frame[3] <= 0.0
        || screenshot_size.0 == 0
        || screenshot_size.1 == 0
    {
        return Err("invalid native or screenshot geometry");
    }
    let tolerance = 1.0;
    if omnibox_frame[0] < window_frame[0] - tolerance
        || omnibox_frame[1] < window_frame[1] - tolerance
        || omnibox_frame[0] + omnibox_frame[2] > window_frame[0] + window_frame[2] + tolerance
        || omnibox_frame[1] + omnibox_frame[3] > window_frame[1] + window_frame[3] + tolerance
    {
        return Err("address-field frame is outside the captured window");
    }
    let scale_x = f64::from(screenshot_size.0) / window_frame[2];
    let scale_y = f64::from(screenshot_size.1) / window_frame[3];
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || (scale_x - scale_y).abs() > 0.15
    {
        return Err("screenshot and native window scales disagree");
    }
    let local_omnibox_bottom = omnibox_frame[1] + omnibox_frame[3] - window_frame[1];
    if local_omnibox_bottom < -tolerance || local_omnibox_bottom > window_frame[3] + tolerance {
        return Err("address-field frame has invalid window-local geometry");
    }
    let left = (window_frame[2] * 0.15 * scale_x).round().max(0.0) as u32;
    let top = ((local_omnibox_bottom + 30.0) * scale_y)
        .round()
        .min(f64::from(screenshot_size.1)) as u32;
    let right = (window_frame[2] * 0.40 * scale_x)
        .round()
        .clamp(0.0, f64::from(screenshot_size.0)) as u32;
    let bottom = ((local_omnibox_bottom + 150.0) * scale_y)
        .round()
        .clamp(0.0, f64::from(screenshot_size.1)) as u32;
    if left >= right || top >= bottom {
        return Err("bounded setup search region is empty");
    }
    Ok(SetupGeometry {
        search: (left, top, right, bottom),
        scale_x,
        scale_y,
    })
}

fn pixel_to_screen(
    window_frame: [f64; 4],
    pixel: (u32, u32),
    geometry: SetupGeometry,
) -> (f64, f64, f64, f64) {
    let local_x = f64::from(pixel.0) / geometry.scale_x;
    let local_y = f64::from(pixel.1) / geometry.scale_y;
    (
        window_frame[0] + local_x,
        window_frame[1] + local_y,
        local_x,
        local_y,
    )
}

fn unique_pixel_checkbox(
    matches: &[(u32, u32, CheckboxState)],
    window_frame: [f64; 4],
    geometry: SetupGeometry,
    descriptor: &BrowserSetupDescriptor,
) -> Result<Option<PixelCheckbox>, BrowserRefusal> {
    let [(center_x, center_y, state)] = matches else {
        return match matches.len() {
            0 => Ok(None),
            _ => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "{}'s exact setup page exposed multiple checkbox-shaped controls in the bounded trusted region",
                    descriptor.product_name
                ),
            )),
        };
    };
    let (screen_x, screen_y, window_local_x, window_local_y) =
        pixel_to_screen(window_frame, (*center_x, *center_y), geometry);
    Ok(Some(PixelCheckbox {
        screen_x,
        screen_y,
        window_local_x,
        window_local_y,
        window_frame,
        state: *state,
    }))
}

fn is_checkbox_edge_pixel(pixel: image::Rgba<u8>) -> bool {
    let [red, green, blue, _] = pixel.0;
    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let neutral_outline = max.saturating_sub(min) <= 20 && (70..=225).contains(&max);
    let chrome_blue = blue > 140 && blue > red.saturating_add(35) && blue > green;
    neutral_outline || chrome_blue
}

fn is_chrome_blue(pixel: image::Rgba<u8>) -> bool {
    let [red, green, blue, _] = pixel.0;
    blue > 140 && blue > red.saturating_add(35) && blue > green
}

fn has_checkbox_border_coverage(
    component: &[(u32, u32)],
    bounds: (u32, u32, u32, u32),
    scale: f64,
) -> bool {
    let (min_x, min_y, max_x, max_y) = bounds;
    let width = max_x - min_x + 1;
    let height = max_y - min_y + 1;
    let corner_inset = (2.0 * scale).round().max(2.0) as u32;
    let doubled_inset = corner_inset.saturating_mul(2);
    if width <= doubled_inset || height <= doubled_inset {
        return false;
    }
    let horizontal_span = width - doubled_inset;
    let vertical_span = height - doubled_inset;
    let horizontal_edges = [min_y, max_y].into_iter().all(|sample_y| {
        let edge_pixels = component
            .iter()
            .filter(|(sample_x, component_y)| {
                *component_y == sample_y
                    && *sample_x >= min_x + corner_inset
                    && *sample_x <= max_x - corner_inset
            })
            .count() as u32;
        edge_pixels * 3 >= horizontal_span * 2
    });
    let vertical_edges = [min_x, max_x].into_iter().all(|sample_x| {
        let edge_pixels = component
            .iter()
            .filter(|(component_x, sample_y)| {
                *component_x == sample_x
                    && *sample_y >= min_y + corner_inset
                    && *sample_y <= max_y - corner_inset
            })
            .count() as u32;
        edge_pixels * 3 >= vertical_span * 2
    });
    horizontal_edges && vertical_edges
}

fn detect_checkbox_pixels(
    image: &image::RgbaImage,
    search: (u32, u32, u32, u32),
    scale: f64,
) -> Vec<(u32, u32, CheckboxState)> {
    use std::collections::VecDeque;

    let (left, top, right, bottom) = search;
    if left >= right || top >= bottom || right > image.width() || bottom > image.height() {
        return Vec::new();
    }
    let width = right - left;
    let height = bottom - top;
    let mut visited = vec![false; (width * height) as usize];
    let min_side = (9.0 * scale).round().max(7.0) as u32;
    let max_side = (30.0 * scale).round().max(min_side as f64) as u32;
    let mut candidates = Vec::new();

    for y in top..bottom {
        for x in left..right {
            let local = ((y - top) * width + (x - left)) as usize;
            if visited[local] || !is_checkbox_edge_pixel(*image.get_pixel(x, y)) {
                continue;
            }
            visited[local] = true;
            let mut queue = VecDeque::from([(x, y)]);
            let mut component = Vec::new();
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (x, x, y, y);
            while let Some((current_x, current_y)) = queue.pop_front() {
                component.push((current_x, current_y));
                min_x = min_x.min(current_x);
                max_x = max_x.max(current_x);
                min_y = min_y.min(current_y);
                max_y = max_y.max(current_y);
                for delta_y in -1i32..=1 {
                    for delta_x in -1i32..=1 {
                        if delta_x == 0 && delta_y == 0 {
                            continue;
                        }
                        let next_x = current_x as i32 + delta_x;
                        let next_y = current_y as i32 + delta_y;
                        if next_x < left as i32
                            || next_x >= right as i32
                            || next_y < top as i32
                            || next_y >= bottom as i32
                        {
                            continue;
                        }
                        let next_x = next_x as u32;
                        let next_y = next_y as u32;
                        let next_local = ((next_y - top) * width + (next_x - left)) as usize;
                        if !visited[next_local]
                            && is_checkbox_edge_pixel(*image.get_pixel(next_x, next_y))
                        {
                            visited[next_local] = true;
                            queue.push_back((next_x, next_y));
                        }
                    }
                }
            }

            let component_width = max_x - min_x + 1;
            let component_height = max_y - min_y + 1;
            let side_delta = component_width.abs_diff(component_height);
            if component_width < min_side
                || component_width > max_side
                || component_height < min_side
                || component_height > max_side
                || side_delta > (3.0 * scale).round().max(2.0) as u32
            {
                continue;
            }
            let perimeter = 2 * (component_width + component_height);
            if component.len() < (perimeter / 3) as usize {
                continue;
            }
            if !has_checkbox_border_coverage(
                component.as_slice(),
                (min_x, min_y, max_x, max_y),
                scale,
            ) {
                continue;
            }
            let center_x = (min_x + max_x) / 2;
            let center_y = (min_y + max_y) / 2;
            let blue_pixels = (min_y..=max_y)
                .flat_map(|sample_y| {
                    (min_x..=max_x).map(move |sample_x| *image.get_pixel(sample_x, sample_y))
                })
                .filter(|pixel| is_chrome_blue(*pixel))
                .count();
            let area = (component_width * component_height) as usize;
            let state = if blue_pixels * 4 >= area {
                CheckboxState::On
            } else {
                let center = *image.get_pixel(center_x, center_y);
                let [red, green, blue, _] = center.0;
                let light_center = red >= 235 && green >= 235 && blue >= 235;
                let dark_center = red.max(green).max(blue) <= 100
                    && red.max(green).max(blue) - red.min(green).min(blue) <= 18;
                if !light_center && !dark_center {
                    continue;
                }
                CheckboxState::Off
            };
            candidates.push((center_x, center_y, state));
        }
    }
    candidates
}

fn exact_pixel_setup_checkbox(
    pid: i32,
    tree: &TreeWalkResult,
    window_id: u32,
    descriptor: &BrowserSetupDescriptor,
    navigation_committed: bool,
) -> Result<Option<PixelCheckbox>, BrowserRefusal> {
    if !navigation_committed {
        return Ok(None);
    }
    if tree.truncated {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s setup accessibility proof was truncated",
                descriptor.product_name
            ),
        ));
    }
    let nodes = &tree.nodes;
    if !native_setup_page_committed(pid, nodes, descriptor) {
        return Ok(None);
    }
    let window_frames = distinct_elements(
        nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.role == "AXWindow"),
        is_same_element,
    )
    .iter()
    .filter_map(|(_, node)| node.frame)
    .collect::<Vec<_>>();
    let [window_frame] = window_frames.as_slice() else {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s exact setup tab did not expose one native window frame",
                descriptor.product_name
            ),
        ));
    };
    let omnibox_frames = setup_url_omniboxes(nodes, descriptor)
        .iter()
        .filter(|(_, node)| node.element_index.is_some())
        .filter_map(|(_, node)| node.frame)
        .collect::<Vec<_>>();
    let [omnibox_frame] = omnibox_frames.as_slice() else {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s exact setup tab did not expose one address-field frame",
                descriptor.product_name
            ),
        ));
    };
    let capture_bounds = crate::windows::window_bounds_by_id(window_id).ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s exact setup window disappeared before capture",
                descriptor.product_name
            ),
        )
    })?;
    let capture_frame = [
        capture_bounds.x,
        capture_bounds.y,
        capture_bounds.width,
        capture_bounds.height,
    ];
    if !frames_agree(*window_frame, capture_frame, 1.0) {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s native and captured setup-window bounds disagree",
                descriptor.product_name
            ),
        ));
    }
    let png = crate::capture::screenshot_window_bytes(window_id).map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!(
                "could not capture {}'s exact setup window: {error}",
                descriptor.product_name
            ),
        )
    })?;
    let screenshot = image::load_from_memory(&png)
        .map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!(
                    "could not decode {}'s exact setup window: {error}",
                    descriptor.product_name
                ),
            )
        })?
        .to_rgba8();
    let geometry = setup_geometry(
        capture_frame,
        *omnibox_frame,
        (screenshot.width(), screenshot.height()),
    )
    .map_err(|cause| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "{}'s setup screenshot geometry was refused: {cause}",
                descriptor.product_name,
            ),
        )
    })?;
    let matches = detect_checkbox_pixels(
        &screenshot,
        geometry.search,
        (geometry.scale_x + geometry.scale_y) / 2.0,
    );
    unique_pixel_checkbox(matches.as_slice(), capture_frame, geometry, descriptor)
}

fn press_pixel_checkbox(
    pid: i32,
    window_id: u32,
    checkbox: PixelCheckbox,
    descriptor: &BrowserSetupDescriptor,
    navigation_committed: bool,
) -> anyhow::Result<bool> {
    // Under the guarded background attach the checkbox is toggled by
    // keyboard, with Chrome left in the background.
    let background = super::platform::guarded_attach_active();
    let click = |delivery: crate::input::mouse::WindowClickDelivery| -> anyhow::Result<()> {
        if matches!(
            delivery,
            crate::input::mouse::WindowClickDelivery::Foreground
        ) {
            std::thread::sleep(Duration::from_millis(60));
            if crate::apps::frontmost_pid() != Some(pid) {
                anyhow::bail!("the approved browser lost foreground before the setup click");
            }
        }
        let current = walk_tree(pid, Some(window_id), None);
        let validation = (|| {
            if current.truncated
                || !navigation_committed
                || !native_setup_page_committed(pid, &current.nodes, descriptor)
            {
                anyhow::bail!("the exact committed setup-page proof changed before the click");
            }
            let frames = current
                .nodes
                .iter()
                .filter(|node| node.role == "AXWindow")
                .filter_map(|node| node.frame)
                .collect::<Vec<_>>();
            let [frame] = frames.as_slice() else {
                anyhow::bail!("the exact setup window frame became ambiguous before the click");
            };
            if frame
                .iter()
                .zip(checkbox.window_frame)
                .any(|(current, captured)| (*current - captured).abs() > 1.0)
            {
                anyhow::bail!("the exact setup window moved before the click");
            }
            if checkbox.screen_x < frame[0]
                || checkbox.screen_y < frame[1]
                || checkbox.screen_x >= frame[0] + frame[2]
                || checkbox.screen_y >= frame[1] + frame[3]
            {
                anyhow::bail!("the setup click point left the exact window");
            }
            let refreshed = exact_pixel_setup_checkbox(pid, &current, window_id, descriptor, true)
                .map_err(|error| anyhow::anyhow!(error.message))?
                .ok_or_else(|| {
                    anyhow::anyhow!("the exact setup checkbox disappeared before the click")
                })?;
            if !checkbox.same_control_as(refreshed, 3.0) || checkbox.state != refreshed.state {
                anyhow::bail!("the exact setup checkbox changed before the click");
            }
            Ok(refreshed)
        })();
        release_actionable_nodes(&current.nodes);
        let refreshed = validation?;
        if matches!(
            delivery,
            crate::input::mouse::WindowClickDelivery::Background
        ) {
            if !toggle_checkbox_by_keyboard(pid, window_id, descriptor) {
                anyhow::bail!("the exact setup checkbox could not be toggled in the background");
            }
        } else {
            crate::input::mouse::click_at_xy_with_window_local(
                pid,
                refreshed.screen_x,
                refreshed.screen_y,
                refreshed.window_local_x,
                refreshed.window_local_y,
                window_id,
                1,
                &[],
                delivery,
            )?;
        }
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    };
    if background {
        return click(crate::input::mouse::WindowClickDelivery::Background).map(|()| false);
    }
    crate::input::skylight::with_foreground_assist(pid, window_id, || {
        click(crate::input::mouse::WindowClickDelivery::Foreground)
    })
}

/// The one AX checkbox carrying the setup label, which the keyboard toggle focuses.
fn keyboard_checkbox(nodes: &[AXNode], descriptor: &BrowserSetupDescriptor) -> Option<usize> {
    let mut matches = nodes.iter().filter(|node| {
        node.role == "AXCheckBox" && node.title.as_deref() == Some(descriptor.checkbox_label)
    });
    match (matches.next(), matches.next()) {
        (Some(node), None) => Some(node.element_ptr),
        _ => None,
    }
}

/// Toggle the setup checkbox with the keyboard: give the exact AX checkbox
/// focus and send Space to the browser's pid while its window is key inside
/// the browser only. Works for a window on another Space, where a pointer
/// event cannot land. The caller re-reads the checkbox state.
fn toggle_checkbox_by_keyboard(
    pid: i32,
    window_id: u32,
    descriptor: &BrowserSetupDescriptor,
) -> bool {
    let mut tree = walk_tree(pid, Some(window_id), None);
    let mut checkbox = keyboard_checkbox(&tree.nodes, descriptor);
    if checkbox.is_none() {
        release_actionable_nodes(&tree.nodes);
        tree = walk_tree(pid, None, None);
        checkbox = keyboard_checkbox(&tree.nodes, descriptor);
    }
    let Some(checkbox) = checkbox else {
        release_actionable_nodes(&tree.nodes);
        return false;
    };
    let toggled = with_background_key_window(pid, window_id, || {
        let focused = unsafe { set_bool_attr_true(checkbox as AXUIElementRef, "AXFocused") };
        std::thread::sleep(Duration::from_millis(60));
        focused == kAXErrorSuccess && crate::input::keyboard::press_key(pid, "space", &[]).is_ok()
    });
    release_actionable_nodes(&tree.nodes);
    std::thread::sleep(Duration::from_millis(150));
    toggled
}

fn checkbox_state(value: Option<bool>) -> Result<CheckboxState, BrowserRefusal> {
    match value {
        Some(false) => Ok(CheckboxState::Off),
        Some(true) => Ok(CheckboxState::On),
        None => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the exact remote-debugging checkbox had an unknown checked state",
        )),
    }
}

pub struct SetupUiHandle {
    descriptor: &'static BrowserSetupDescriptor,
    close_button: Option<usize>,
    dia_tab: Option<(String, String)>,
    enable_attempted: bool,
    trusted_checkbox_fallback_attempted: bool,
    pixel_checkbox_attempts: u8,
    last_pixel_checkbox_attempt: Option<Instant>,
    setup_navigation_committed: bool,
    remote_debugging_mutation_possible: bool,
    pixel_checkbox: Option<PixelCheckbox>,
    pub opened_setup_page: bool,
    pub enabled_remote_debugging: bool,
    pub used_bounded_pixel_fallback: bool,
    pub focused_setup_address_field: bool,
    pub foregrounded_window: bool,
    pub injected_global_input: bool,
}

fn remote_debugging_cleanup_required(enabled: bool, mutation_possible: bool) -> bool {
    enabled || mutation_possible
}

impl SetupUiHandle {
    fn rollback_remote_debugging(&mut self, pid: i32, window_id: u32) -> bool {
        if !remote_debugging_cleanup_required(
            self.enabled_remote_debugging,
            self.remote_debugging_mutation_possible,
        ) {
            return true;
        }
        let deadline = Instant::now() + SETUP_UI_UPDATE_TIMEOUT;
        let mut pressed_rollback = false;
        let mut trusted_fallback_attempted = false;
        loop {
            let tree = walk_tree(pid, Some(window_id), None);
            let checkbox = exact_setup_checkbox(&tree, self.descriptor);
            let result = match checkbox {
                Ok(Some(element)) if self.descriptor.product == BrowserProduct::Dia => {
                    match dia_remote_debugging_on(pid) {
                        Some(false) => Some(true),
                        None => Some(false),
                        Some(true) if pressed_rollback => None,
                        Some(true) => {
                            pressed_rollback = true;
                            self.foregrounded_window = true;
                            self.injected_global_input = true;
                            let clicked = click_dia_checkbox(
                                pid,
                                window_id,
                                &tree.nodes,
                                element,
                                self.dia_tab.as_ref(),
                                self.descriptor,
                            );
                            release_actionable_nodes(&tree.nodes);
                            if clicked.is_err() {
                                return false;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                            continue;
                        }
                    }
                }
                Ok(Some(element)) => {
                    let value = unsafe { copy_binary_attr(element as AXUIElementRef, "AXValue") };
                    match checkbox_state(value) {
                        Ok(CheckboxState::Off) => Some(true),
                        Ok(CheckboxState::On) => {
                            if !pressed_rollback {
                                let pressed =
                                    unsafe { perform_action(element as AXUIElementRef, "AXPress") };
                                if pressed == kAXErrorSuccess {
                                    pressed_rollback = true;
                                    None
                                } else {
                                    Some(false)
                                }
                            } else if uses_trusted_checkbox_fallback(self.descriptor.product)
                                && !trusted_fallback_attempted
                                && super::platform::guarded_attach_active()
                            {
                                trusted_fallback_attempted = true;
                                release_actionable_nodes(&tree.nodes);
                                toggle_checkbox_by_keyboard(pid, window_id, self.descriptor);
                                continue;
                            } else if self.descriptor.product == BrowserProduct::MicrosoftEdge
                                && !trusted_fallback_attempted
                            {
                                let center =
                                    unsafe { element_screen_center(element as AXUIElementRef) };
                                trusted_fallback_attempted = true;
                                release_actionable_nodes(&tree.nodes);
                                let Some((x, y)) = center else {
                                    return false;
                                };
                                self.foregrounded_window = true;
                                self.injected_global_input = true;
                                let restored = foreground_click(
                                    pid,
                                    window_id,
                                    "the approved browser lost foreground before the rollback click",
                                    || Ok((x, y)),
                                )
                                .unwrap_or(false);
                                if !restored {
                                    return false;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                                continue;
                            } else {
                                None
                            }
                        }
                        Err(_) => Some(false),
                    }
                }
                Ok(None) => {
                    let pixel_checkbox = exact_pixel_setup_checkbox(
                        pid,
                        &tree,
                        window_id,
                        self.descriptor,
                        self.setup_navigation_committed,
                    );
                    if matches!(pixel_checkbox, Ok(Some(_))) {
                        self.used_bounded_pixel_fallback = true;
                    }
                    match pixel_checkbox {
                        Ok(Some(
                            checkbox @ PixelCheckbox {
                                state: CheckboxState::Off,
                                ..
                            },
                        )) => Some(
                            self.pixel_checkbox
                                .is_none_or(|original| original.same_control_as(checkbox, 3.0)),
                        ),
                        Ok(Some(checkbox)) if !trusted_fallback_attempted => {
                            if self
                                .pixel_checkbox
                                .is_some_and(|original| !original.same_control_as(checkbox, 3.0))
                            {
                                Some(false)
                            } else {
                                trusted_fallback_attempted = true;
                                release_actionable_nodes(&tree.nodes);
                                self.injected_global_input = true;
                                match press_pixel_checkbox(
                                    pid,
                                    window_id,
                                    checkbox,
                                    self.descriptor,
                                    self.setup_navigation_committed,
                                ) {
                                    Ok(fronted) => self.foregrounded_window |= fronted,
                                    Err(_) => return false,
                                }
                                std::thread::sleep(Duration::from_millis(100));
                                continue;
                            }
                        }
                        Ok(Some(_)) | Ok(None) => None,
                        Err(_) => Some(false),
                    }
                }
                Err(_) => Some(false),
            };
            release_actionable_nodes(&tree.nodes);
            if let Some(done) = result {
                if done {
                    self.enabled_remote_debugging = false;
                    self.remote_debugging_mutation_possible = false;
                }
                return done;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn abort(mut self, pid: i32, window_id: u32, error: BrowserRefusal) -> BrowserRefusal {
        let enabled_remote_debugging =
            self.enabled_remote_debugging || self.remote_debugging_mutation_possible;
        let restored_remote_debugging = self.rollback_remote_debugging(pid, window_id);
        let used_bounded_pixel_fallback = self.used_bounded_pixel_fallback;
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
                "used_bounded_pixel_fallback": used_bounded_pixel_fallback,
                "foregrounded_window": foregrounded_window,
                "injected_global_input": injected_global_input,
                "restored_remote_debugging": restored_remote_debugging,
            },
            "cause": cause,
        }))
    }

    pub fn close_for_success(
        mut self,
        pid: i32,
        window_id: u32,
    ) -> Result<Option<bool>, BrowserRefusal> {
        // The tab id stays on the handle until the close succeeds, so rollback
        // keeps proving that exact tab and cleanup can retry the close.
        if let Some((window, tab)) = self.dia_tab.clone() {
            if close_dia_tab(&window, &tab) {
                self.dia_tab = None;
                return Ok(Some(true));
            }
            return Err(self.abort(
                pid,
                window_id,
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "Dia refused to close the temporary setup tab",
                ),
            ));
        }
        let Some(element) = self.close_button.take() else {
            return Ok(None);
        };
        let result = unsafe { perform_action(element as AXUIElementRef, "AXPress") };
        unsafe { CFRelease(element as CFTypeRef) };
        if result == kAXErrorSuccess {
            return Ok(Some(true));
        }
        let product_name = self.descriptor.product_name;
        Err(self.abort(
            pid,
            window_id,
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "{}'s exact temporary-tab Close action became stale before AXPress",
                    product_name
                ),
            ),
        ))
    }

    /// Close the temporary setup tab. `None` means the approved window was
    /// already displaying the exact setup page and no tab was opened.
    pub fn close(mut self) -> Option<bool> {
        if let Some((window, tab)) = self.dia_tab.take() {
            return Some(close_dia_tab(&window, &tab));
        }
        let element = self.close_button.take()?;
        let result = unsafe { perform_action(element as AXUIElementRef, "AXPress") };
        unsafe { CFRelease(element as CFTypeRef) };
        Some(result == kAXErrorSuccess)
    }
}

impl Drop for SetupUiHandle {
    fn drop(&mut self) {
        if let Some((window, tab)) = self.dia_tab.take() {
            close_dia_tab(&window, &tab);
        }
        if let Some(element) = self.close_button.take() {
            let _ = unsafe { perform_action(element as AXUIElementRef, "AXPress") };
            unsafe { CFRelease(element as CFTypeRef) };
        }
    }
}

type PendingSetupKey = (i32, u32);

fn pending_setups() -> &'static Mutex<HashMap<PendingSetupKey, SetupUiHandle>> {
    static PENDING: OnceLock<Mutex<HashMap<PendingSetupKey, SetupUiHandle>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn retain_pending(
    pid: i32,
    window_id: u32,
    handle: SetupUiHandle,
) -> Result<(), BrowserRefusal> {
    let mut pending = pending_setups().lock().unwrap();
    if pending.contains_key(&(pid, window_id)) {
        drop(pending);
        return Err(handle.abort(
            pid,
            window_id,
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingAmbiguous,
                "another approved browser setup is already pending for this exact window",
            ),
        ));
    }
    pending.insert((pid, window_id), handle);
    Ok(())
}

pub fn commit_pending(pid: i32, window_id: u32) -> Result<bool, BrowserRefusal> {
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
    Ok(handle.close_for_success(pid, window_id)?.unwrap_or(false))
}

pub fn abort_pending(pid: i32, window_id: u32, error: BrowserRefusal) -> BrowserRefusal {
    match pending_setups().lock().unwrap().remove(&(pid, window_id)) {
        Some(handle) => handle.abort(pid, window_id, error),
        None => error.with_detail(serde_json::json!({
            "setup_cleanup": "the exact pending browser setup cleanup handle was missing"
        })),
    }
}

fn set_remote_debugging(
    pid: i32,
    window_id: u32,
    descriptor: &'static BrowserSetupDescriptor,
    desired_enabled: bool,
) -> Result<SetupUiHandle, BrowserRefusal> {
    let budget = SetupDeadline::start();
    let initial = initial_setup_tree(pid, window_id, descriptor);
    let initial_checkbox = exact_setup_checkbox(&initial, descriptor);
    let mut handle = match initial_checkbox {
        Ok(Some(_)) => SetupUiHandle {
            descriptor,
            close_button: None,
            dia_tab: None,
            enable_attempted: false,
            trusted_checkbox_fallback_attempted: false,
            pixel_checkbox_attempts: 0,
            last_pixel_checkbox_attempt: None,
            setup_navigation_committed: false,
            remote_debugging_mutation_possible: false,
            pixel_checkbox: None,
            opened_setup_page: false,
            enabled_remote_debugging: false,
            used_bounded_pixel_fallback: false,
            focused_setup_address_field: false,
            foregrounded_window: false,
            injected_global_input: false,
        },
        Ok(None) if descriptor.product == BrowserProduct::Dia => {
            let opened = open_dia_setup_tab(&initial.nodes, descriptor);
            release_actionable_nodes(&initial.nodes);
            SetupUiHandle {
                descriptor,
                close_button: None,
                dia_tab: Some(opened?),
                enable_attempted: false,
                trusted_checkbox_fallback_attempted: false,
                pixel_checkbox_attempts: 0,
                last_pixel_checkbox_attempt: None,
                setup_navigation_committed: false,
                remote_debugging_mutation_possible: false,
                pixel_checkbox: None,
                opened_setup_page: true,
                enabled_remote_debugging: false,
                used_bounded_pixel_fallback: false,
                focused_setup_address_field: false,
                foregrounded_window: false,
                injected_global_input: false,
            }
        }
        Ok(None) => {
            let new_tab = new_tab_button(&initial.nodes, descriptor);
            let new_tab = match new_tab {
                Ok(element) => element,
                Err(error) => {
                    release_actionable_nodes(&initial.nodes);
                    return Err(error);
                }
            };
            // Under the guarded background attach, the window is made key inside
            // Chrome first, so the New Tab action has no reason to activate it.
            let pressed = if super::platform::guarded_attach_active() {
                with_background_key_window(pid, window_id, || unsafe {
                    perform_action(new_tab as AXUIElementRef, "AXPress")
                })
            } else {
                unsafe { perform_action(new_tab as AXUIElementRef, "AXPress") }
            };
            if pressed != kAXErrorSuccess {
                release_actionable_nodes(&initial.nodes);
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    format!(
                        "{}'s exact New Tab action became stale before AXPress",
                        descriptor.product_name
                    ),
                ));
            }
            let deadline = budget.step(SETUP_UI_UPDATE_TIMEOUT);
            let (created, close_button) = loop {
                let created = walk_tree(pid, Some(window_id), None);
                match new_tab_close_button(&initial.nodes, &created, descriptor) {
                    Ok(Some(element)) => break (created, element),
                    Ok(None) if Instant::now() < deadline => {
                        release_actionable_nodes(&created.nodes);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(None) => {
                        release_actionable_nodes(&initial.nodes);
                        release_actionable_nodes(&created.nodes);
                        let reason = if created.truncated {
                            format!(
                                "{}'s accessibility walk stayed truncated after New Tab",
                                descriptor.product_name
                            )
                        } else {
                            format!(
                                "{} did not expose exactly one newly created tab",
                                descriptor.product_name
                            )
                        };
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserWrongTargetRefused,
                            reason,
                        )
                        .with_detail(serde_json::json!({
                            "setup_side_effects": {
                                "opened_setup_page": "unknown",
                                "closed_setup_page": false,
                                "enabled_remote_debugging": false,
                            }
                        })));
                    }
                    Err(error) => {
                        release_actionable_nodes(&initial.nodes);
                        release_actionable_nodes(&created.nodes);
                        return Err(error.with_detail(serde_json::json!({
                            "setup_side_effects": {
                                "opened_setup_page": "unknown",
                                "closed_setup_page": false,
                                "enabled_remote_debugging": false,
                            }
                        })));
                    }
                }
            };
            release_actionable_nodes(&initial.nodes);
            let mut handle = SetupUiHandle {
                descriptor,
                close_button: Some(close_button),
                dia_tab: None,
                enable_attempted: false,
                trusted_checkbox_fallback_attempted: false,
                pixel_checkbox_attempts: 0,
                last_pixel_checkbox_attempt: None,
                setup_navigation_committed: false,
                remote_debugging_mutation_possible: false,
                pixel_checkbox: None,
                opened_setup_page: true,
                enabled_remote_debugging: false,
                used_bounded_pixel_fallback: false,
                focused_setup_address_field: false,
                foregrounded_window: false,
                injected_global_input: false,
            };
            let omnibox = unique_omnibox(&created.nodes, descriptor);
            let omnibox = match omnibox {
                Ok(element) => element,
                Err(error) => {
                    release_actionable_nodes(&created.nodes);
                    return Err(handle.abort(pid, window_id, error));
                }
            };
            let focused = unsafe { perform_action(omnibox as AXUIElementRef, "AXPress") };
            if focused != kAXErrorSuccess {
                release_actionable_nodes(&created.nodes);
                return Err(handle.abort(
                    pid,
                    window_id,
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        format!(
                            "{}'s exact address field became stale before AXPress",
                            descriptor.product_name
                        ),
                    ),
                ));
            }
            handle.focused_setup_address_field = true;
            let wrote_url = unsafe {
                set_string_attr(omnibox as AXUIElementRef, "AXValue", descriptor.setup_url)
            };
            if wrote_url != kAXErrorSuccess {
                release_actionable_nodes(&created.nodes);
                return Err(handle.abort(
                    pid,
                    window_id,
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        format!(
                            "{}'s exact address field rejected the fixed setup URL",
                            descriptor.product_name
                        ),
                    ),
                ));
            }
            let exact_value = unsafe { copy_string_attr(omnibox as AXUIElementRef, "AXValue") }
                .is_some_and(|value| value.trim().eq_ignore_ascii_case(descriptor.setup_url));
            let can_confirm = created
                .nodes
                .iter()
                .any(|node| node.element_ptr == omnibox && has_action(node, "AXConfirm"));
            let confirmed = exact_value
                && can_confirm
                && unsafe { perform_action(omnibox as AXUIElementRef, "AXConfirm") }
                    == kAXErrorSuccess;
            unsafe { CFRetain(omnibox as CFTypeRef) };
            release_actionable_nodes(&created.nodes);
            if !exact_value {
                unsafe { CFRelease(omnibox as CFTypeRef) };
                return Err(handle.abort(
                    pid,
                    window_id,
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        format!(
                            "{}'s exact address field did not retain the fixed setup URL",
                            descriptor.product_name
                        ),
                    ),
                ));
            }
            // The omnibox commits a URL only on real keystrokes. Under the
            // guarded background attach, type it with
            // events routed to Chrome's pid while its window is key inside
            // Chrome only, so Chrome stays in the background.
            let showing_setup_page = || {
                let tree = walk_tree(pid, Some(window_id), None);
                let shown = tree.nodes.iter().any(|node| {
                    node.role == "AXWindow"
                        && node.title.as_deref().is_some_and(|title| {
                            descriptor
                                .page_titles
                                .iter()
                                .any(|page| title.starts_with(page))
                        })
                });
                release_actionable_nodes(&tree.nodes);
                shown
            };
            let typed_in_background = !confirmed
                && super::platform::guarded_attach_active()
                && with_background_key_window(pid, window_id, || {
                    let _ = unsafe { perform_action(omnibox as AXUIElementRef, "AXPress") };
                    let _ = unsafe { set_bool_attr_true(omnibox as AXUIElementRef, "AXFocused") };
                    std::thread::sleep(Duration::from_millis(60));
                    let typed = crate::input::keyboard::press_key(pid, "a", &["cmd"])
                        .and_then(|()| crate::input::keyboard::type_text(pid, descriptor.setup_url))
                        .is_ok()
                        && await_exact_value(
                            || unsafe { copy_string_attr(omnibox as AXUIElementRef, "AXValue") },
                            descriptor.setup_url,
                            TYPED_URL_SETTLE_TIMEOUT,
                            Duration::from_millis(50),
                        )
                        .is_ok();
                    if !typed || crate::input::keyboard::press_key(pid, "return", &[]).is_err() {
                        return false;
                    }
                    let deadline = Instant::now() + Duration::from_millis(3000);
                    while Instant::now() < deadline {
                        if showing_setup_page() {
                            return true;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    false
                });
            if confirmed || typed_in_background {
                unsafe { CFRelease(omnibox as CFTypeRef) };
            } else {
                let deadline = budget.step(SETUP_UI_UPDATE_TIMEOUT);
                let suggestion = loop {
                    let popup = walk_tree(pid, Some(window_id), None);
                    match exact_omnibox_suggestion(&popup.nodes, descriptor) {
                        Ok(Some(element)) => break Ok(Some((popup, element))),
                        Ok(None) if Instant::now() < deadline => {
                            release_actionable_nodes(&popup.nodes);
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Ok(None) => {
                            release_actionable_nodes(&popup.nodes);
                            break Ok(None);
                        }
                        Err(error) => {
                            release_actionable_nodes(&popup.nodes);
                            break Err(error);
                        }
                    }
                };
                match suggestion {
                    Ok(Some((popup, suggestion))) => {
                        unsafe { CFRelease(omnibox as CFTypeRef) };
                        let navigation =
                            unsafe { perform_action(suggestion as AXUIElementRef, "AXPress") };
                        release_actionable_nodes(&popup.nodes);
                        if navigation != kAXErrorSuccess {
                            return Err(handle.abort(
                                pid,
                                window_id,
                                BrowserRefusal::new(
                                    BrowserRefusalCode::BrowserWrongTargetRefused,
                                    format!(
                                        "{}'s exact fixed-URL suggestion became stale before AXPress",
                                        descriptor.product_name
                                    ),
                                ),
                            ));
                        }
                    }
                    Ok(None) if super::platform::guarded_attach_active() => {
                        unsafe { CFRelease(omnibox as CFTypeRef) };
                        return Err(handle.abort(
                            pid,
                            window_id,
                            BrowserRefusal::new(
                                BrowserRefusalCode::BackgroundUnavailable,
                                format!(
                                    "{} did not open the setup page in the background, and the \
                                     remaining route needs the foreground, which a background \
                                     attach never takes. The setup was rolled back; \
                                     setup_side_effects lists anything left. Retry with \
                                     delivery_mode:\"foreground\" only when nobody is using this \
                                     screen or the user agreed to the browser coming forward.",
                                    descriptor.product_name
                                ),
                            )
                            .with_detail(serde_json::json!({
                                "limitation": "setup_requires_foreground",
                                "alternative_delivery_mode": "foreground",
                            })),
                        ));
                    }
                    Ok(None) => {
                        handle.foregrounded_window = true;
                        handle.injected_global_input = true;
                        let navigated = crate::input::skylight::with_foreground_assist(
                            pid,
                            window_id,
                            || {
                                std::thread::sleep(Duration::from_millis(60));
                                if crate::apps::frontmost_pid() != Some(pid) {
                                    anyhow::bail!(
                                        "the approved browser lost foreground before setup navigation"
                                    );
                                }
                                let exact_value = unsafe {
                                    copy_string_attr(omnibox as AXUIElementRef, "AXValue")
                                }
                                .is_some_and(|value| {
                                    value.trim().eq_ignore_ascii_case(descriptor.setup_url)
                                });
                                if !exact_value {
                                    anyhow::bail!(
                                        "the exact address field no longer contained the fixed setup URL"
                                    );
                                }
                                let focused = unsafe {
                                    perform_action(omnibox as AXUIElementRef, "AXPress")
                                };
                                if focused != kAXErrorSuccess {
                                    anyhow::bail!(
                                        "the exact address field became stale before setup navigation"
                                    );
                                }
                                let _ = unsafe {
                                    set_bool_attr_true(omnibox as AXUIElementRef, "AXFocused")
                                };
                                std::thread::sleep(Duration::from_millis(60));
                                let focused_element = unsafe { focused_element_of_pid(pid) };
                                let exact_focus = focused_element.is_some_and(|element| {
                                    let matches = is_same_element(element as usize, omnibox);
                                    unsafe { CFRelease(element as CFTypeRef) };
                                    matches
                                });
                                if !exact_focus {
                                    anyhow::bail!(
                                        "the exact address field did not own keyboard focus"
                                    );
                                }
                                crate::input::keyboard::press_key_global(
                                    PromptInput::Refuse,
                                    "a",
                                    &["cmd"],
                                )?;
                                std::thread::sleep(Duration::from_millis(30));
                                crate::input::keyboard::type_text(pid, descriptor.setup_url)?;
                                // The omnibox applies queued keystrokes
                                // asynchronously; a single fixed-delay read
                                // can observe a prefix of the URL. Poll the
                                // exact value within a bound before refusing.
                                let typed = await_exact_value(
                                    || unsafe {
                                        copy_string_attr(omnibox as AXUIElementRef, "AXValue")
                                    },
                                    descriptor.setup_url,
                                    TYPED_URL_SETTLE_TIMEOUT,
                                    Duration::from_millis(50),
                                );
                                if let Err(observed) = typed {
                                    anyhow::bail!(
                                        "trusted setup typing did not retain the fixed URL (observed {} of {} characters)",
                                        observed.map_or(0, |value| value.trim().chars().count()),
                                        descriptor.setup_url.chars().count()
                                    );
                                }
                                crate::input::keyboard::press_key_global(
                                    PromptInput::Refuse,
                                    "return",
                                    &[],
                                )?;
                                std::thread::sleep(Duration::from_millis(100));
                                Ok(())
                            },
                        )
                        .and_then(|fronted| {
                            if fronted {
                                Ok(())
                            } else {
                                Err(anyhow::anyhow!(
                                    "the bounded setup foreground assist was unavailable"
                                ))
                            }
                        });
                        unsafe { CFRelease(omnibox as CFTypeRef) };
                        if let Err(error) = navigated {
                            return Err(handle.abort(
                                pid,
                                window_id,
                                BrowserRefusal::new(
                                    BrowserRefusalCode::BrowserWrongTargetRefused,
                                    format!(
                                        "could not navigate the exact approved {} setup tab: {error}",
                                        descriptor.product_name
                                    ),
                                ),
                            ));
                        }
                    }
                    Err(error) => {
                        unsafe { CFRelease(omnibox as CFTypeRef) };
                        return Err(handle.abort(pid, window_id, error));
                    }
                }
            }
            handle.setup_navigation_committed = true;
            handle
        }
        Err(error) => {
            release_actionable_nodes(&initial.nodes);
            return Err(error);
        }
    };
    if !handle.opened_setup_page {
        release_actionable_nodes(&initial.nodes);
    }

    let deadline = budget.step(EXISTING_PROFILE_SETUP_READY_TIMEOUT);
    loop {
        let mut tree = walk_tree(pid, Some(window_id), None);
        if super::platform::guarded_attach_active()
            && !tree.nodes.iter().any(|node| node.role == "AXCheckBox")
        {
            // A page loaded while Chrome is on another Space can be missing
            // from the window-scoped walk; the application walk reaches it.
            let app_tree = walk_tree(pid, None, None);
            if app_tree.nodes.iter().any(|node| node.role == "AXCheckBox") {
                release_actionable_nodes(&tree.nodes);
                tree = app_tree;
            } else {
                release_actionable_nodes(&app_tree.nodes);
            }
        }
        let checkbox = exact_setup_checkbox(&tree, descriptor);
        match checkbox {
            Ok(Some(element)) if descriptor.product == BrowserProduct::Dia => {
                let Some(enabled) = dia_remote_debugging_on(pid) else {
                    release_actionable_nodes(&tree.nodes);
                    return Err(handle.abort(
                        pid,
                        window_id,
                        BrowserRefusal::new(
                            BrowserRefusalCode::BrowserRouteUnavailable,
                            "could not read Dia's remote-debugging state from its attested user-data directory",
                        ),
                    ));
                };
                if enabled == desired_enabled {
                    if desired_enabled && handle.enable_attempted {
                        handle.enabled_remote_debugging = true;
                    } else if !desired_enabled {
                        handle.enabled_remote_debugging = false;
                        handle.remote_debugging_mutation_possible = false;
                    }
                    release_actionable_nodes(&tree.nodes);
                    return Ok(handle);
                }
                if !handle.enable_attempted {
                    handle.enable_attempted = true;
                    handle.remote_debugging_mutation_possible = true;
                    handle.foregrounded_window = true;
                    handle.injected_global_input = true;
                    let clicked = click_dia_checkbox(
                        pid,
                        window_id,
                        &tree.nodes,
                        element,
                        handle.dia_tab.as_ref(),
                        descriptor,
                    );
                    release_actionable_nodes(&tree.nodes);
                    if let Err(error) = clicked {
                        return Err(handle.abort(pid, window_id, error));
                    }
                    continue;
                }
                release_actionable_nodes(&tree.nodes);
            }
            Ok(Some(element)) => {
                let value = unsafe { copy_binary_attr(element as AXUIElementRef, "AXValue") };
                match checkbox_state(value) {
                    Ok(state) if (state == CheckboxState::On) == desired_enabled => {
                        if desired_enabled
                            && (handle.enable_attempted
                                || handle.remote_debugging_mutation_possible)
                        {
                            handle.enabled_remote_debugging = true;
                        } else if !desired_enabled {
                            handle.enabled_remote_debugging = false;
                            handle.remote_debugging_mutation_possible = false;
                        }
                        release_actionable_nodes(&tree.nodes);
                        return Ok(handle);
                    }
                    Ok(_) => {
                        if !handle.enable_attempted {
                            handle.enable_attempted = true;
                            handle.remote_debugging_mutation_possible = true;
                            let pressed =
                                unsafe { perform_action(element as AXUIElementRef, "AXPress") };
                            release_actionable_nodes(&tree.nodes);
                            if pressed != kAXErrorSuccess {
                                return Err(handle.abort(pid, window_id, BrowserRefusal::new(
                                    BrowserRefusalCode::BrowserWrongTargetRefused,
                                    "the exact remote-debugging checkbox became stale before AXPress",
                                )));
                            }
                            continue;
                        }

                        if uses_trusted_checkbox_fallback(descriptor.product)
                            && !handle.trusted_checkbox_fallback_attempted
                            && super::platform::guarded_attach_active()
                        {
                            handle.trusted_checkbox_fallback_attempted = true;
                            release_actionable_nodes(&tree.nodes);
                            toggle_checkbox_by_keyboard(pid, window_id, descriptor);
                            continue;
                        }

                        if descriptor.product == BrowserProduct::MicrosoftEdge
                            && !handle.trusted_checkbox_fallback_attempted
                        {
                            let center =
                                unsafe { element_screen_center(element as AXUIElementRef) };
                            handle.trusted_checkbox_fallback_attempted = true;
                            release_actionable_nodes(&tree.nodes);
                            let Some((x, y)) = center else {
                                return Err(handle.abort(
                                    pid,
                                    window_id,
                                    BrowserRefusal::new(
                                        BrowserRefusalCode::BrowserWrongTargetRefused,
                                        "the exact remote-debugging checkbox had no stable screen center",
                                    ),
                                ));
                            };
                            handle.foregrounded_window = true;
                            handle.injected_global_input = true;
                            let clicked = foreground_click(
                                pid,
                                window_id,
                                "the approved browser lost foreground before the setup click",
                                || Ok((x, y)),
                            )
                            .and_then(|fronted| {
                                if fronted {
                                    Ok(())
                                } else {
                                    Err(anyhow::anyhow!(
                                        "the bounded {} foreground assist was unavailable",
                                        descriptor.product_name
                                    ))
                                }
                            });
                            if let Err(error) = clicked {
                                return Err(handle.abort(
                                    pid,
                                    window_id,
                                    BrowserRefusal::new(
                                        BrowserRefusalCode::BrowserWrongTargetRefused,
                                        format!(
                                            "could not toggle the exact {} remote-debugging checkbox: {error}",
                                            descriptor.product_name
                                        ),
                                    ),
                                ));
                            }
                            continue;
                        }

                        release_actionable_nodes(&tree.nodes);
                    }
                    Err(error) => {
                        release_actionable_nodes(&tree.nodes);
                        return Err(handle.abort(pid, window_id, error));
                    }
                }
            }
            // The guarded attach toggles a checkbox found by pixels through
            // its AX element, which Chrome may expose after the page paints.
            Ok(None)
                if super::platform::guarded_attach_active()
                    && keyboard_checkbox(&tree.nodes, descriptor).is_none() =>
            {
                release_actionable_nodes(&tree.nodes)
            }
            Ok(None) => match exact_pixel_setup_checkbox(
                pid,
                &tree,
                window_id,
                descriptor,
                handle.setup_navigation_committed,
            ) {
                Ok(Some(checkbox)) if (checkbox.state == CheckboxState::On) == desired_enabled => {
                    handle.used_bounded_pixel_fallback = true;
                    if handle
                        .pixel_checkbox
                        .is_some_and(|original| !original.same_control_as(checkbox, 3.0))
                    {
                        release_actionable_nodes(&tree.nodes);
                        return Err(handle.abort(
                            pid,
                            window_id,
                            BrowserRefusal::new(
                                BrowserRefusalCode::BrowserWrongTargetRefused,
                                format!(
                                    "the exact {} remote-debugging checkbox changed identity after the setup click",
                                    descriptor.product_name
                                ),
                            ),
                        ));
                    }
                    if desired_enabled && handle.remote_debugging_mutation_possible {
                        handle.enabled_remote_debugging = true;
                    } else if !desired_enabled {
                        handle.enabled_remote_debugging = false;
                        handle.remote_debugging_mutation_possible = false;
                    }
                    release_actionable_nodes(&tree.nodes);
                    return Ok(handle);
                }
                Ok(Some(checkbox))
                    if pixel_checkbox_click_allowed(
                        handle.pixel_checkbox_attempts,
                        handle.last_pixel_checkbox_attempt,
                        Instant::now(),
                        handle.pixel_checkbox,
                        checkbox,
                    ) =>
                {
                    handle.pixel_checkbox_attempts += 1;
                    handle.last_pixel_checkbox_attempt = Some(Instant::now());
                    handle.remote_debugging_mutation_possible = true;
                    handle.pixel_checkbox.get_or_insert(checkbox);
                    handle.used_bounded_pixel_fallback = true;
                    release_actionable_nodes(&tree.nodes);
                    handle.injected_global_input = true;
                    match press_pixel_checkbox(
                        pid,
                        window_id,
                        checkbox,
                        descriptor,
                        handle.setup_navigation_committed,
                    ) {
                        Ok(fronted) => handle.foregrounded_window |= fronted,
                        Err(error) => {
                            return Err(handle.abort(
                                pid,
                                window_id,
                                BrowserRefusal::new(
                                    BrowserRefusalCode::BrowserWrongTargetRefused,
                                    format!(
                                        "could not toggle the exact {} remote-debugging checkbox: {error}",
                                        descriptor.product_name
                                    ),
                                ),
                            ));
                        }
                    }
                    continue;
                }
                Ok(Some(_)) | Ok(None) => release_actionable_nodes(&tree.nodes),
                Err(error) => {
                    release_actionable_nodes(&tree.nodes);
                    return Err(handle.abort(pid, window_id, error));
                }
            },
            Err(error) => {
                release_actionable_nodes(&tree.nodes);
                return Err(handle.abort(pid, window_id, error));
            }
        }
        if Instant::now() >= deadline {
            return Err(handle.abort(
                pid,
                window_id,
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    format!(
                        "the exact {} remote-debugging setup page did not become ready",
                        descriptor.product_name
                    ),
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn enable(
    pid: i32,
    window_id: u32,
    descriptor: &'static BrowserSetupDescriptor,
) -> Result<SetupUiHandle, BrowserRefusal> {
    set_remote_debugging(pid, window_id, descriptor, true)
}

pub fn disable(
    pid: i32,
    window_id: u32,
    descriptor: &'static BrowserSetupDescriptor,
) -> Result<bool, BrowserRefusal> {
    let handle = set_remote_debugging(pid, window_id, descriptor, false)?;
    Ok(handle.close().unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::browser::{existing_profile_setup_descriptor, BrowserProduct};

    fn chrome() -> &'static BrowserSetupDescriptor {
        existing_profile_setup_descriptor(BrowserProduct::GoogleChrome).unwrap()
    }

    #[test]
    fn setup_ui_steps_allow_slow_browsers_within_the_overall_setup_budget() {
        // Brave with ~40 tabs took ~2.8 s to expose a new tab in the AX tree.
        assert!(SETUP_UI_UPDATE_TIMEOUT >= Duration::from_secs(5));
        assert!(
            SETUP_UI_UPDATE_TIMEOUT
                <= cua_driver_core::browser::EXISTING_PROFILE_SETUP_READY_TIMEOUT
        );
    }

    #[test]
    fn setup_steps_share_one_deadline_instead_of_adding_up() {
        let now = Instant::now();
        let overall = now + SETUP_TOTAL_TIMEOUT;
        // Each step runs its full allowance while the budget lasts.
        assert_eq!(
            step_deadline(overall, now, SETUP_UI_UPDATE_TIMEOUT),
            now + SETUP_UI_UPDATE_TIMEOUT
        );
        // Chaining the worst-case steps, each starting when the last one
        // timed out, never passes the shared deadline.
        let mut clock = now;
        for cap in [
            SETUP_UI_UPDATE_TIMEOUT,
            SETUP_UI_UPDATE_TIMEOUT,
            cua_driver_core::browser::EXISTING_PROFILE_SETUP_READY_TIMEOUT,
        ] {
            clock = step_deadline(overall, clock, cap);
        }
        assert_eq!(clock, overall);
        // A step that starts after the budget is spent gets no time.
        let late = overall + Duration::from_secs(1);
        assert_eq!(
            step_deadline(overall, late, SETUP_UI_UPDATE_TIMEOUT),
            overall
        );
    }

    #[test]
    fn setup_budget_and_rollback_fit_inside_the_daemon_shutdown_timeout() {
        // `rt.shutdown_timeout` in the daemon's serve loop is 30 s.
        assert!(SETUP_TOTAL_TIMEOUT + SETUP_UI_UPDATE_TIMEOUT < Duration::from_secs(30));
        assert!(SETUP_TOTAL_TIMEOUT >= SETUP_UI_UPDATE_TIMEOUT);
    }

    #[test]
    fn trusted_checkbox_fallback_is_limited_to_edge_and_brave() {
        assert!(uses_trusted_checkbox_fallback(
            BrowserProduct::MicrosoftEdge
        ));
        assert!(uses_trusted_checkbox_fallback(BrowserProduct::Brave));
        for product in [
            BrowserProduct::GoogleChrome,
            BrowserProduct::Chromium,
            BrowserProduct::Vivaldi,
            BrowserProduct::Other,
        ] {
            assert!(!uses_trusted_checkbox_fallback(product));
        }
    }

    fn node(role: &str, title: Option<&str>, value: Option<&str>, actions: &[&str]) -> AXNode {
        AXNode {
            element_index: (!actions.is_empty()).then_some(0),
            role: role.to_owned(),
            title: title.map(str::to_owned),
            value: value.map(str::to_owned),
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: actions.iter().map(|value| (*value).to_owned()).collect(),
            custom_actions: vec![],
            element_ptr: 7,
            depth: 0,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    fn tree_node(role: &str, title: Option<&str>, pointer: usize, depth: usize) -> AXNode {
        let mut node = node(role, title, None, &["AXPress"]);
        node.element_ptr = pointer;
        node.depth = depth;
        node
    }

    fn tree(nodes: Vec<AXNode>) -> TreeWalkResult {
        TreeWalkResult {
            tree_markdown: String::new(),
            nodes,
            truncated: false,
            depth_truncated: false,
            walk: cua_driver_core::walk_budget::WalkBudget::nodes_only(0).outcome(),
            window_scope: Some(crate::ax::WindowScope::Matched),
            ax_enumeration: None,
        }
    }

    struct ApplicationElement(AXUIElementRef);

    impl ApplicationElement {
        fn new(pid: i32) -> Self {
            Self(unsafe { crate::ax::bindings::AXUIElementCreateApplication(pid) })
        }
    }

    impl Drop for ApplicationElement {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0 as CFTypeRef) };
        }
    }

    #[test]
    fn new_tab_button_accepts_repeated_accessibility_identity() {
        let elements = (0..4)
            .map(|_| ApplicationElement::new(std::process::id() as i32))
            .collect::<Vec<_>>();
        let nodes = elements
            .iter()
            .map(|element| tree_node("AXButton", Some("New Tab"), element.0 as usize, 1))
            .collect::<Vec<_>>();

        assert_eq!(
            new_tab_button(&nodes, chrome()).unwrap(),
            elements[0].0 as usize
        );
    }

    #[test]
    fn new_tab_button_refuses_distinct_identities_at_the_same_frame() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let second = ApplicationElement::new(std::process::id() as i32 + 1);
        let mut nodes = vec![
            tree_node("AXButton", Some("New Tab"), first.0 as usize, 1),
            tree_node("AXButton", Some("New Tab"), second.0 as usize, 1),
        ];
        for node in &mut nodes {
            node.frame = Some([1628.0, 35.0, 28.0, 41.0]);
        }
        assert_eq!(nodes[0].frame, nodes[1].frame);
        assert_eq!(
            new_tab_button(&nodes, chrome()).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn unretained_nodes_are_never_collapsed() {
        // Nodes without an element_index carry pointers the walker already
        // released; they must not be compared, even at the same address.
        let mut first = tree_node("AXButton", Some("New Tab"), 7, 1);
        let mut second = tree_node("AXButton", Some("New Tab"), 7, 1);
        first.element_index = None;
        second.element_index = None;
        let nodes = [first, second];
        let distinct = distinct_elements(nodes.iter().enumerate(), |_, _| {
            panic!("released pointers must not reach CFEqual")
        });
        assert_eq!(distinct.len(), 2);
    }

    #[test]
    fn new_tab_button_requires_an_exact_actionable_match() {
        let nodes = vec![
            node("AXButton", Some("New Tab"), None, &[]),
            node("AXRadioButton", Some("New Tab"), None, &["AXPress"]),
            node("AXButton", Some("New Tab preview"), None, &["AXPress"]),
        ];
        assert_eq!(
            new_tab_button(&nodes, chrome()).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    /// Native tab strip of a zh-Hans Chrome 156 window, as walked on macOS
    /// 26.6.2: window buttons, tab search, two tabs with their close buttons,
    /// and the new-tab control overlapping the last tab by 6pt.
    fn localized_tab_strip() -> Vec<AXNode> {
        let strip = |role: &str, index: usize, parent: Option<usize>, frame: [f64; 4]| {
            let mut node = tree_node(role, None, 100 + index, 1);
            node.element_index = Some(index);
            node.parent_element_index = parent;
            node.frame = Some(frame);
            node
        };
        let mut nodes = vec![
            strip("AXWindow", 0, None, [0.0, 33.0, 1512.0, 886.0]),
            strip("AXPopUpButton", 1, Some(0), [92.0, 39.0, 28.0, 28.0]),
            strip("AXRadioButton", 2, Some(0), [114.0, 33.0, 163.0, 41.0]),
            strip("AXButton", 3, Some(2), [235.0, 39.0, 28.0, 28.0]),
            strip("AXRadioButton", 4, Some(0), [259.0, 33.0, 163.0, 41.0]),
            strip("AXButton", 5, Some(4), [380.0, 39.0, 28.0, 28.0]),
            strip("AXButton", 6, Some(0), [416.0, 33.0, 28.0, 41.0]),
            strip("AXButton", 7, Some(0), [12.0, 45.5, 16.0, 16.0]),
        ];
        nodes[6].title = Some("新标签页".to_owned());
        nodes
    }

    #[test]
    fn new_tab_button_selects_the_localized_control_spanning_the_tab_strip() {
        let mut nodes = localized_tab_strip();
        let mut page_button = tree_node("AXButton", Some("新标签页"), 200, 4);
        page_button.frame = Some([600.0, 33.0, 28.0, 41.0]);
        page_button.in_web_content = true;
        nodes.push(page_button);
        assert_eq!(new_tab_button(&nodes, chrome()).unwrap(), 106);

        nodes[6].title = Some("New Tab".to_owned());
        assert_eq!(new_tab_button(&nodes, chrome()).unwrap(), 106);
    }

    #[test]
    fn structural_new_tab_button_requires_every_condition() {
        let same = |left: usize, right: usize| left == right;
        let decoy = |change: &dyn Fn(&mut AXNode)| {
            let mut nodes = localized_tab_strip();
            let mut extra = nodes[6].clone();
            extra.element_index = Some(8);
            extra.element_ptr = 108;
            extra.frame = Some([460.0, 33.0, 28.0, 41.0]);
            change(&mut extra);
            nodes.push(extra);
            structural_new_tab_button(&nodes, same)
        };
        // Sanity: an unchanged decoy makes the row ambiguous.
        assert!(decoy(&|_| {}).is_err());
        assert_eq!(
            decoy(&|node| node.parent_element_index = Some(4)).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.in_web_content = true).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.actions = vec!["AXShowMenu".to_owned()]).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.frame = Some([460.0, 33.0, 0.0, 41.0])).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.frame = Some([460.0, 39.0, 28.0, 41.0])).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.frame = Some([460.0, 33.0, 28.0, 28.0])).unwrap(),
            Some(106)
        );
        assert_eq!(
            decoy(&|node| node.role = "AXPopUpButton".to_owned()).unwrap(),
            Some(106)
        );
    }

    #[test]
    fn structural_new_tab_button_refuses_ambiguity_and_a_split_tab_row() {
        let same = |left: usize, right: usize| left == right;
        let mut nodes = localized_tab_strip();
        let mut extra = tree_node("AXButton", Some("标签页分组"), 110, 1);
        extra.parent_element_index = Some(0);
        extra.frame = Some([450.0, 33.0, 60.0, 41.0]);
        nodes.push(extra);
        let error = structural_new_tab_button(&nodes, same).unwrap_err();
        assert_eq!(error.code, BrowserRefusalCode::BrowserWrongTargetRefused);

        // Tabs of the topmost row with different heights refuse.
        let mut nodes = localized_tab_strip();
        nodes[4].frame = Some([259.0, 33.0, 163.0, 30.0]);
        assert_eq!(structural_new_tab_button(&nodes, same).unwrap(), None);
        nodes.retain(|node| node.role != "AXRadioButton");
        assert_eq!(structural_new_tab_button(&nodes, same).unwrap(), None);
    }

    #[test]
    fn structural_new_tab_button_ignores_a_tabbed_bubble_below_the_strip() {
        // Chrome in zh-Hans offers to translate an English page in a bubble
        // whose language tabs are native AXRadioButtons under the toolbar.
        let mut bubble = Vec::new();
        for (index, x) in [(8, 1160.0), (9, 1250.0)] {
            let mut tab = tree_node("AXRadioButton", Some("英语"), 100 + index, 3);
            tab.element_index = Some(index);
            tab.parent_element_index = Some(0);
            tab.frame = Some([x, 118.0, 80.0, 30.0]);
            bubble.push(tab);
        }
        let mut close = tree_node("AXButton", Some("关闭"), 110, 3);
        close.element_index = Some(10);
        close.parent_element_index = Some(0);
        close.frame = Some([1400.0, 118.0, 28.0, 30.0]);
        bubble.push(close);
        let same = |left: usize, right: usize| left == right;
        // The bubble may come before or after the tab strip in the walk.
        let mut after_strip = localized_tab_strip();
        after_strip.extend(bubble.iter().cloned());
        assert_eq!(
            structural_new_tab_button(&after_strip, same).unwrap(),
            Some(106)
        );
        let mut before_strip = localized_tab_strip();
        before_strip.splice(1..1, bubble);
        assert_eq!(
            structural_new_tab_button(&before_strip, same).unwrap(),
            Some(106)
        );
    }

    #[test]
    fn structural_new_tab_button_treats_a_grouped_tab_control_as_inside_the_tab() {
        let same = |left: usize, right: usize| left == right;
        let mut nodes = localized_tab_strip();
        let mut group = tree_node("AXGroup", None, 108, 2);
        group.element_index = Some(8);
        group.parent_element_index = Some(4);
        group.frame = Some([259.0, 33.0, 163.0, 41.0]);
        let mut grouped = tree_node("AXButton", Some("静音"), 109, 3);
        grouped.element_index = Some(9);
        grouped.parent_element_index = Some(8);
        grouped.frame = Some([340.0, 33.0, 28.0, 41.0]);
        nodes.extend([group, grouped]);
        assert_eq!(structural_new_tab_button(&nodes, same).unwrap(), Some(106));
    }

    #[test]
    fn structural_new_tab_button_ignores_a_tab_strip_with_non_finite_geometry() {
        let same = |left: usize, right: usize| left == right;
        let mut nodes = localized_tab_strip();
        nodes[2].frame = Some([114.0, f64::NAN, 163.0, 41.0]);
        nodes[4].frame = Some([259.0, f64::NAN, 163.0, 41.0]);
        assert_eq!(structural_new_tab_button(&nodes, same).unwrap(), None);
        nodes[4].frame = Some([259.0, 33.0, 163.0, 41.0]);
        nodes[2].frame = Some([114.0, 33.0, f64::INFINITY, 41.0]);
        assert_eq!(structural_new_tab_button(&nodes, same).unwrap(), None);
    }

    #[test]
    fn new_tab_cleanup_waits_for_a_complete_walk() {
        let before = vec![tree_node("AXRadioButton", Some("首页"), 10, 2)];
        let mut after = before.clone();
        after.push(tree_node("AXRadioButton", Some("新标签页"), 20, 2));
        after.push(tree_node("AXButton", Some("静音"), 21, 3));
        let mut partial = tree(after);
        partial.truncated = true;
        assert_eq!(
            new_tab_close_button(&before, &partial, chrome()).unwrap(),
            None
        );
    }

    #[test]
    fn new_tab_cleanup_ignores_page_radio_buttons() {
        let before = vec![
            tree_node("AXRadioButton", Some("首页"), 10, 2),
            tree_node("AXButton", Some("关闭"), 11, 3),
        ];
        let mut page_radio = tree_node("AXRadioButton", Some("选项"), 40, 5);
        page_radio.in_web_content = true;
        let mut page_button = tree_node("AXButton", Some("删除"), 41, 6);
        page_button.in_web_content = true;
        let mut after = before.clone();
        after.extend([page_radio, page_button]);
        let same = |left: usize, right: usize| left == right;
        assert_eq!(
            select_new_tab_close_button(&before, &after, same, chrome()).unwrap(),
            None
        );

        after.push(tree_node("AXRadioButton", Some("新标签页"), 20, 2));
        after.push(tree_node("AXButton", Some("关闭"), 21, 3));
        assert_eq!(
            select_new_tab_close_button(&before, &after, same, chrome()).unwrap(),
            Some(21)
        );
    }

    #[test]
    fn new_tab_cleanup_selects_the_one_localized_button_inside_the_new_tab() {
        let before = vec![
            tree_node("AXRadioButton", Some("首页"), 10, 2),
            tree_node("AXButton", Some("关闭"), 11, 3),
        ];
        let mut after = before.clone();
        after.push(tree_node("AXRadioButton", Some("新标签页"), 20, 2));
        after.push(tree_node("AXButton", Some("关闭"), 21, 3));
        after.push(tree_node("AXButton", Some("新标签页"), 30, 1));

        assert_eq!(
            select_new_tab_close_button(&before, &after, |left, right| left == right, chrome())
                .unwrap(),
            Some(21)
        );

        let refused = |after: &[AXNode]| {
            select_new_tab_close_button(&before, after, |left, right| left == right, chrome())
                .unwrap_err()
                .code
                == BrowserRefusalCode::BrowserWrongTargetRefused
        };
        let mut both = after.clone();
        both.insert(4, tree_node("AXButton", Some("静音"), 22, 3));
        assert!(refused(&both));
    }

    #[test]
    fn a_find_bar_holding_the_setup_url_is_not_the_address_field() {
        let url = chrome().setup_url;
        let mut omnibox = node("AXTextField", Some("地址和搜索栏"), Some(url), &["AXPress"]);
        omnibox.element_ptr = 0;
        omnibox.element_index = None;
        assert!(omnibox_reads_setup_url(&[omnibox.clone()], chrome()));

        // Real address field elsewhere, find bar holding the setup URL.
        let mut address = omnibox.clone();
        address.value = Some("https://example.com/".to_owned());
        let mut find_bar = omnibox.clone();
        find_bar.title = Some("查找".to_owned());
        assert!(!omnibox_reads_setup_url(
            &[address.clone(), find_bar.clone()],
            chrome()
        ));
        assert!(!native_setup_page_proven(
            &[address.clone(), find_bar.clone()],
            chrome()
        ));

        address.title = Some("Address and search bar".to_owned());
        find_bar.title = Some("Find".to_owned());
        assert!(!omnibox_reads_setup_url(&[address, find_bar], chrome()));
    }

    #[test]
    fn a_hidden_unpressable_native_field_leaves_the_localized_address_field() {
        // zh-Hans Chrome 156 on chrome://inspect also exposes an unnamed,
        // empty native text field that cannot be pressed.
        // Distinct real elements, because distinct_elements compares them
        // with CFEqual.
        let field = ApplicationElement::new(std::process::id() as i32);
        let other = ApplicationElement::new(std::process::id() as i32 + 1);
        let url = chrome().setup_url;
        let mut omnibox = node(
            "AXTextField",
            Some("地址和搜索栏"),
            Some(url),
            &["AXPress", "AXShowMenu"],
        );
        omnibox.element_ptr = field.0 as usize;
        let mut hidden = node("AXTextField", None, None, &["AXShowMenu", "AXConfirm"]);
        hidden.element_ptr = other.0 as usize;
        let mut tab = tree_node(
            "AXRadioButton",
            Some(chrome().page_titles[0]),
            other.0 as usize,
            1,
        );
        tab.selected = Some(true);
        assert!(omnibox_reads_setup_url(
            &[omnibox.clone(), hidden.clone()],
            chrome()
        ));
        assert!(native_setup_page_proven(&[omnibox, hidden, tab], chrome()));
    }

    #[test]
    fn localized_omnibox_is_the_one_native_text_field() {
        let mut omnibox = node(
            "AXTextField",
            Some("地址和搜索栏"),
            Some("x.com/home"),
            &["AXPress", "AXShowMenu"],
        );
        omnibox.element_ptr = 30;
        let mut page_field = node("AXTextField", Some("搜索"), None, &["AXPress"]);
        page_field.element_ptr = 31;
        page_field.in_web_content = true;
        assert_eq!(
            unique_omnibox(&[omnibox.clone(), page_field], chrome()).unwrap(),
            30
        );

        // Two distinct native fields refuse; real elements, because
        // distinct_elements compares them with CFEqual.
        let first = ApplicationElement::new(std::process::id() as i32);
        let distinct = ApplicationElement::new(std::process::id() as i32 + 1);
        let fields = [first.0, distinct.0].map(|element| {
            let mut field = omnibox.clone();
            field.element_ptr = element as usize;
            field
        });
        assert_eq!(
            unique_omnibox(&fields, chrome()).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );

        omnibox.value = Some(chrome().setup_url.to_owned());
        assert!(omnibox_reads_setup_url(&[omnibox.clone()], chrome()));
        omnibox.in_web_content = true;
        assert!(!omnibox_reads_setup_url(&[omnibox], chrome()));
    }

    #[test]
    fn actionable_selectors_collapse_only_repeated_accessibility_identities() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let repeated = ApplicationElement::new(std::process::id() as i32);
        let distinct = ApplicationElement::new(std::process::id() as i32 + 1);
        for (role, label) in [
            ("AXCheckBox", chrome().checkbox_label),
            ("AXTextField", "Address and search bar"),
        ] {
            let mut nodes = vec![
                tree_node(role, Some(label), first.0 as usize, 1),
                tree_node(role, Some(label), repeated.0 as usize, 1),
            ];
            assert_eq!(
                unique_actionable(&nodes, role, label, "AXPress").unwrap(),
                Some(first.0 as usize)
            );
            nodes.push(tree_node(role, Some(label), distinct.0 as usize, 1));
            assert_eq!(
                unique_actionable(&nodes, role, label, "AXPress")
                    .unwrap_err()
                    .code,
                BrowserRefusalCode::BrowserWrongTargetRefused
            );
        }
    }

    #[test]
    fn native_setup_proof_counts_identities_not_repeated_entries() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let repeated = ApplicationElement::new(std::process::id() as i32);
        let distinct = ApplicationElement::new(std::process::id() as i32 + 1);
        let mut omnibox = tree_node(
            "AXTextField",
            Some("Address and search bar"),
            first.0 as usize,
            1,
        );
        omnibox.value = Some(chrome().setup_url.into());
        let mut repeated_omnibox = omnibox.clone();
        repeated_omnibox.element_ptr = repeated.0 as usize;
        let mut tab = tree_node(
            "AXRadioButton",
            Some(chrome().page_titles[0]),
            first.0 as usize,
            1,
        );
        tab.selected = Some(true);
        let mut repeated_tab = tab.clone();
        repeated_tab.element_ptr = repeated.0 as usize;
        let mut nodes = vec![omnibox, repeated_omnibox, tab.clone(), repeated_tab];
        assert!(native_setup_page_proven(&nodes, chrome()));
        tab.element_ptr = distinct.0 as usize;
        nodes.push(tab);
        assert!(!native_setup_page_proven(&nodes, chrome()));
    }

    #[test]
    fn checkbox_requires_exact_internal_page_proof() {
        let nodes = vec![
            node("AXWebArea", Some(chrome().page_titles[0]), None, &[]),
            node("AXHeading", Some(chrome().page_heading), None, &[]),
            node(
                "AXTextField",
                Some("Address and search bar"),
                Some(chrome().setup_url),
                &["AXPress"],
            ),
            node(
                "AXCheckBox",
                Some(chrome().checkbox_label),
                None,
                &["AXPress"],
            ),
        ];
        assert_eq!(
            exact_setup_checkbox(&tree(nodes.clone()), chrome()).unwrap(),
            Some(7)
        );

        let mut wrong_url = nodes.clone();
        wrong_url[2].value = Some("https://example.test/".to_owned());
        assert_eq!(
            exact_setup_checkbox(&tree(wrong_url), chrome()).unwrap(),
            None
        );
    }

    #[test]
    fn checkbox_requires_one_address_field_holding_the_setup_url() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let second = ApplicationElement::new(std::process::id() as i32 + 1);
        let field = || {
            node(
                "AXTextField",
                Some("Address and search bar"),
                Some(chrome().setup_url),
                &["AXPress"],
            )
        };
        let mut nodes = vec![
            node("AXWebArea", Some(chrome().page_titles[0]), None, &[]),
            node("AXHeading", Some(chrome().page_heading), None, &[]),
            field(),
            field(),
            node(
                "AXCheckBox",
                Some(chrome().checkbox_label),
                None,
                &["AXPress"],
            ),
        ];
        nodes[2].element_ptr = first.0 as usize;
        nodes[3].element_ptr = second.0 as usize;
        assert_eq!(exact_setup_checkbox(&tree(nodes), chrome()).unwrap(), None);
    }

    #[test]
    fn the_keyboard_toggle_needs_exactly_one_labelled_ax_checkbox() {
        let label = chrome().checkbox_label;
        let checkbox = || node("AXCheckBox", Some(label), None, &["AXPress"]);
        let other = || node("AXCheckBox", Some("Other"), None, &["AXPress"]);

        assert_eq!(keyboard_checkbox(&[other()], chrome()), None);
        assert_eq!(keyboard_checkbox(&[other(), checkbox()], chrome()), Some(7));
        assert_eq!(keyboard_checkbox(&[checkbox(), checkbox()], chrome()), None);
    }

    #[test]
    fn checkbox_matcher_refuses_ambiguity() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let second = ApplicationElement::new(std::process::id() as i32 + 1);
        let mut nodes = vec![
            node("AXWebArea", Some(chrome().page_titles[0]), None, &[]),
            node("AXHeading", Some(chrome().page_heading), None, &[]),
            node(
                "AXTextField",
                Some("Address and search bar"),
                Some(chrome().setup_url),
                &["AXPress"],
            ),
            node(
                "AXCheckBox",
                Some(chrome().checkbox_label),
                None,
                &["AXPress"],
            ),
            node(
                "AXCheckBox",
                Some(chrome().checkbox_label),
                None,
                &["AXPress"],
            ),
        ];
        nodes[3].element_ptr = first.0 as usize;
        nodes[4].element_ptr = second.0 as usize;
        assert_eq!(
            exact_setup_checkbox(&tree(nodes), chrome())
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn typed_setup_url_is_confirmed_after_late_keystrokes_but_never_a_different_value() {
        let url = "edge://inspect/#remote-debugging";
        let mut reads = ["edge://ins", "edge://inspect/#remote", url].into_iter();
        assert_eq!(
            await_exact_value(
                || reads.next().map(str::to_owned),
                url,
                Duration::from_secs(1),
                Duration::from_millis(1),
            ),
            Ok(())
        );
        assert_eq!(
            await_exact_value(
                || Some(format!("{url}x")),
                url,
                Duration::from_millis(20),
                Duration::from_millis(1),
            ),
            Err(Some(format!("{url}x")))
        );
        assert!(TYPED_URL_SETTLE_TIMEOUT < EXISTING_PROFILE_SETUP_READY_TIMEOUT);
    }

    #[test]
    fn setup_tab_proof_survives_chromium_status_suffixes_only() {
        // Hosted macOS Chrome 153 renamed the selected setup tab a few seconds
        // after load, while the local-network alert delayed confirmation
        // (#4121). The exact-name proof then never matched again.
        let omnibox = node(
            "AXTextField",
            Some("Address and search bar"),
            Some(chrome().setup_url),
            &["AXPress"],
        );
        let tab_named = |name: &str| {
            let mut tab = node("AXRadioButton", None, Some("1"), &["AXPress"]);
            tab.description = Some(name.to_owned());
            tab.selected = Some(true);
            tab
        };
        let title = chrome().page_titles[0];
        for name in [
            title.to_owned(),
            format!("{title} - Memory usage - 38.3 MB"),
            format!("{title} - Speicherverbrauch – 38,3 MB"),
        ] {
            assert!(
                native_setup_page_proven(&[omnibox.clone(), tab_named(&name)], chrome()),
                "{name:?} must still prove the selected setup tab"
            );
        }
        for name in [
            format!("{title}X"),
            format!("{title}- Memory usage"),
            format!("Other {title}"),
            format!("x - {title}"),
        ] {
            assert!(
                !native_setup_page_proven(&[omnibox.clone(), tab_named(&name)], chrome()),
                "{name:?} must not prove the selected setup tab"
            );
        }
    }

    #[test]
    fn pixel_fallback_requires_exact_url_and_selected_internal_tab() {
        let omnibox = node(
            "AXTextField",
            Some("Address and search bar"),
            Some(chrome().setup_url),
            &["AXPress"],
        );
        let mut selected_tab = node(
            "AXRadioButton",
            Some(chrome().page_titles[0]),
            Some("1"),
            &["AXPress"],
        );
        selected_tab.selected = Some(true);
        assert!(native_setup_page_proven(
            &[omnibox.clone(), selected_tab.clone()],
            chrome()
        ));

        selected_tab.selected = Some(false);
        assert!(!native_setup_page_proven(
            &[omnibox.clone(), selected_tab],
            chrome()
        ));
        let mut wrong_url = omnibox;
        wrong_url.value = Some("https://example.test/".to_owned());
        assert!(!native_setup_page_proven(&[wrong_url], chrome()));

        let mut popup = node("AXWebArea", Some("Omnibox Popup"), None, &[]);
        popup.depth = 1;
        assert!(!native_setup_page_proven(
            &[
                node(
                    "AXTextField",
                    Some("Address and search bar"),
                    Some(chrome().setup_url),
                    &["AXPress"],
                ),
                {
                    let mut tab = node(
                        "AXRadioButton",
                        Some(chrome().page_titles[0]),
                        Some("1"),
                        &["AXPress"],
                    );
                    tab.selected = Some(true);
                    tab
                },
                popup,
            ],
            chrome()
        ));
    }

    #[test]
    fn pixel_fallback_requires_committed_navigation_and_complete_ax_proof() {
        let truncated = TreeWalkResult {
            tree_markdown: String::new(),
            nodes: Vec::new(),
            truncated: true,
            depth_truncated: false,
            walk: cua_driver_core::walk_budget::WalkOutcome::timed_out(
                1000,
                std::time::Duration::from_millis(1000),
            ),
            window_scope: Some(crate::ax::WindowScope::Matched),
            ax_enumeration: None,
        };
        assert!(
            exact_pixel_setup_checkbox(0, &truncated, 0, chrome(), false)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            exact_pixel_setup_checkbox(0, &truncated, 0, chrome(), true)
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        assert_eq!(
            exact_setup_checkbox(&truncated, chrome()).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn only_the_setup_url_in_the_omnibox_makes_the_page_part_of_the_proof() {
        let omnibox = |url: &str| {
            node(
                "AXTextField",
                Some("Address and search bar"),
                Some(url),
                &["AXPress"],
            )
        };
        assert!(omnibox_reads_setup_url(
            &[omnibox(" CHROME://inspect/#remote-debugging ")],
            chrome()
        ));
        assert!(!omnibox_reads_setup_url(
            &[
                omnibox("https://example.com/"),
                node(
                    "AXWebArea",
                    Some("Inspect with Chrome Developer Tools"),
                    None,
                    &[]
                )
            ],
            chrome()
        ));
        assert!(!omnibox_reads_setup_url(&[], chrome()));
    }

    #[test]
    fn pixel_checkbox_detector_distinguishes_off_and_on() {
        let mut unchecked =
            image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for coordinate in 100..=112 {
            unchecked.put_pixel(coordinate, 80, image::Rgba([120, 120, 120, 255]));
            unchecked.put_pixel(coordinate, 92, image::Rgba([120, 120, 120, 255]));
            unchecked.put_pixel(100, coordinate - 20, image::Rgba([120, 120, 120, 255]));
            unchecked.put_pixel(112, coordinate - 20, image::Rgba([120, 120, 120, 255]));
        }
        assert_eq!(
            detect_checkbox_pixels(&unchecked, (50, 50, 200, 150), 1.0),
            vec![(106, 86, CheckboxState::Off)]
        );

        let mut checked = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for y in 80..=92 {
            for x in 100..=112 {
                checked.put_pixel(x, y, image::Rgba([26, 115, 232, 255]));
            }
        }
        checked.put_pixel(104, 86, image::Rgba([255, 255, 255, 255]));
        checked.put_pixel(105, 87, image::Rgba([255, 255, 255, 255]));
        checked.put_pixel(106, 86, image::Rgba([255, 255, 255, 255]));
        assert_eq!(
            detect_checkbox_pixels(&checked, (50, 50, 200, 150), 1.0),
            vec![(106, 86, CheckboxState::On)]
        );
    }

    #[test]
    fn pixel_checkbox_detector_refuses_non_square_noise() {
        let mut image = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for x in 80..=180 {
            image.put_pixel(x, 90, image::Rgba([120, 120, 120, 255]));
        }
        assert!(detect_checkbox_pixels(&image, (50, 50, 200, 150), 1.0).is_empty());
    }

    #[test]
    fn pixel_checkbox_detector_rejects_square_text_glyphs() {
        let mut image = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for x in 100..=112 {
            image.put_pixel(x, 80, image::Rgba([120, 120, 120, 255]));
            image.put_pixel(x, 92, image::Rgba([120, 120, 120, 255]));
            image.put_pixel(100, x - 20, image::Rgba([120, 120, 120, 255]));
            image.put_pixel(112, x - 20, image::Rgba([120, 120, 120, 255]));
        }

        // One connected square-ish text glyph has an empty center and enough
        // perimeter to pass the detector's pre-existing size, density, and
        // state filters, but it does not have four substantially occupied
        // straight edges.
        for (x, y) in [
            (144, 80),
            (145, 80),
            (146, 80),
            (142, 81),
            (143, 81),
            (141, 82),
            (140, 83),
            (140, 84),
            (140, 85),
            (140, 86),
            (140, 87),
            (141, 88),
            (142, 89),
            (143, 89),
            (144, 90),
            (145, 90),
            (146, 90),
            (147, 89),
            (148, 89),
            (149, 88),
            (150, 87),
            (150, 86),
            (150, 85),
            (150, 84),
            (150, 83),
            (149, 82),
            (148, 81),
            (147, 81),
        ] {
            image.put_pixel(x, y, image::Rgba([120, 120, 120, 255]));
        }

        assert!(detect_checkbox_pixels(&image, (130, 70, 170, 110), 1.0).is_empty());
        assert_eq!(
            detect_checkbox_pixels(&image, (50, 50, 200, 150), 1.0),
            vec![(106, 86, CheckboxState::Off)]
        );
    }

    #[test]
    fn pixel_checkbox_detector_accepts_rounded_antialiased_outlines() {
        fn rounded_outline(
            image: &mut image::RgbaImage,
            left: u32,
            top: u32,
            side: u32,
            radius: u32,
            border: image::Rgba<u8>,
            antialias: image::Rgba<u8>,
        ) {
            let right = left + side - 1;
            let bottom = top + side - 1;
            for offset in radius..side - radius {
                image.put_pixel(left + offset, top, border);
                image.put_pixel(left + offset, bottom, border);
                image.put_pixel(left, top + offset, border);
                image.put_pixel(right, top + offset, border);
            }
            for offset in 1..radius {
                image.put_pixel(left + radius - offset, top + offset, border);
                image.put_pixel(right - radius + offset, top + offset, border);
                image.put_pixel(left + radius - offset, bottom - offset, border);
                image.put_pixel(right - radius + offset, bottom - offset, border);
            }
            for (x, y) in [
                (left + radius - 1, top),
                (right - radius + 1, top),
                (left + radius - 1, bottom),
                (right - radius + 1, bottom),
            ] {
                image.put_pixel(x, y, antialias);
            }
        }

        let mut light = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        rounded_outline(
            &mut light,
            100,
            80,
            13,
            2,
            image::Rgba([120, 120, 120, 255]),
            image::Rgba([238, 238, 238, 255]),
        );
        assert_eq!(
            detect_checkbox_pixels(&light, (50, 50, 200, 150), 1.0),
            vec![(106, 86, CheckboxState::Off)]
        );

        let mut retina = image::RgbaImage::from_pixel(600, 400, image::Rgba([32, 33, 36, 255]));
        rounded_outline(
            &mut retina,
            100,
            120,
            26,
            4,
            image::Rgba([154, 160, 166, 255]),
            image::Rgba([55, 56, 59, 255]),
        );
        assert_eq!(
            detect_checkbox_pixels(&retina, (50, 80, 250, 220), 2.0),
            vec![(112, 132, CheckboxState::Off)]
        );
    }

    #[test]
    fn pixel_checkbox_detector_preserves_ambiguity() {
        let mut image = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for left in [80, 140] {
            for coordinate in 0..=12 {
                image.put_pixel(left + coordinate, 80, image::Rgba([120, 120, 120, 255]));
                image.put_pixel(left + coordinate, 92, image::Rgba([120, 120, 120, 255]));
                image.put_pixel(left, 80 + coordinate, image::Rgba([120, 120, 120, 255]));
                image.put_pixel(
                    left + 12,
                    80 + coordinate,
                    image::Rgba([120, 120, 120, 255]),
                );
            }
        }
        assert_eq!(
            detect_checkbox_pixels(&image, (50, 50, 200, 150), 1.0).len(),
            2
        );
    }

    #[test]
    fn pixel_checkbox_detector_supports_retina_dark_mode_and_focus_ring() {
        let mut retina = image::RgbaImage::from_pixel(600, 400, image::Rgba([32, 33, 36, 255]));
        for coordinate in 0..=25 {
            retina.put_pixel(100 + coordinate, 120, image::Rgba([154, 160, 166, 255]));
            retina.put_pixel(100 + coordinate, 145, image::Rgba([154, 160, 166, 255]));
            retina.put_pixel(100, 120 + coordinate, image::Rgba([154, 160, 166, 255]));
            retina.put_pixel(125, 120 + coordinate, image::Rgba([154, 160, 166, 255]));
        }
        assert_eq!(
            detect_checkbox_pixels(&retina, (50, 80, 250, 220), 2.0),
            vec![(112, 132, CheckboxState::Off)]
        );

        let mut focused = image::RgbaImage::from_pixel(400, 250, image::Rgba([255, 255, 255, 255]));
        for coordinate in 0..=16 {
            focused.put_pixel(98 + coordinate, 78, image::Rgba([120, 120, 120, 255]));
            focused.put_pixel(98 + coordinate, 94, image::Rgba([120, 120, 120, 255]));
            focused.put_pixel(98, 78 + coordinate, image::Rgba([120, 120, 120, 255]));
            focused.put_pixel(114, 78 + coordinate, image::Rgba([120, 120, 120, 255]));
        }
        assert_eq!(
            detect_checkbox_pixels(&focused, (50, 50, 200, 150), 1.0),
            vec![(106, 86, CheckboxState::Off)]
        );
    }

    #[test]
    fn pixel_checkbox_detector_enforces_bounded_zoom_geometry() {
        fn outlined_box(side: u32) -> image::RgbaImage {
            let mut image =
                image::RgbaImage::from_pixel(100, 100, image::Rgba([255, 255, 255, 255]));
            for coordinate in 0..side {
                image.put_pixel(20 + coordinate, 20, image::Rgba([120, 120, 120, 255]));
                image.put_pixel(
                    20 + coordinate,
                    20 + side - 1,
                    image::Rgba([120, 120, 120, 255]),
                );
                image.put_pixel(20, 20 + coordinate, image::Rgba([120, 120, 120, 255]));
                image.put_pixel(
                    20 + side - 1,
                    20 + coordinate,
                    image::Rgba([120, 120, 120, 255]),
                );
            }
            image
        }

        assert_eq!(
            detect_checkbox_pixels(&outlined_box(20), (0, 0, 100, 100), 1.0).len(),
            1
        );
        assert!(detect_checkbox_pixels(&outlined_box(6), (0, 0, 100, 100), 1.0).is_empty());
        assert!(detect_checkbox_pixels(&outlined_box(40), (0, 0, 100, 100), 1.0).is_empty());
    }

    #[test]
    fn setup_geometry_validates_scale_and_round_trips_retina_coordinates() {
        let frame = [-100.0, 50.0, 400.0, 250.0];
        let omnibox = [-90.0, 60.0, 380.0, 30.0];
        let geometry = setup_geometry(frame, omnibox, (800, 500)).unwrap();
        assert_eq!(geometry.scale_x, 2.0);
        assert_eq!(geometry.scale_y, 2.0);
        assert_eq!(geometry.search, (120, 140, 320, 380));
        assert_eq!(
            pixel_to_screen(frame, (212, 172), geometry),
            (6.0, 136.0, 106.0, 86.0)
        );

        assert!(setup_geometry(frame, omnibox, (800, 400)).is_err());
        assert!(setup_geometry([0.0, 0.0, 0.0, 250.0], omnibox, (800, 500)).is_err());
        assert!(setup_geometry(frame, omnibox, (200, 125)).is_ok());
        assert!(setup_geometry(frame, [-110.0, 60.0, 380.0, 30.0], (800, 500)).is_err());
        assert!(setup_geometry(frame, [-90.0, 290.0, 380.0, 30.0], (800, 500)).is_err());
    }

    #[test]
    fn unique_pixel_checkbox_preserves_ambiguity_and_control_identity() {
        let geometry = SetupGeometry {
            search: (0, 0, 400, 250),
            scale_x: 1.0,
            scale_y: 1.0,
        };
        assert!(
            unique_pixel_checkbox(&[], [0.0, 0.0, 400.0, 250.0], geometry, chrome())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            unique_pixel_checkbox(
                &[(106, 86, CheckboxState::Off), (166, 86, CheckboxState::On)],
                [0.0, 0.0, 400.0, 250.0],
                geometry,
                chrome(),
            )
            .unwrap_err()
            .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        let original = unique_pixel_checkbox(
            &[(106, 86, CheckboxState::Off)],
            [0.0, 0.0, 400.0, 250.0],
            geometry,
            chrome(),
        )
        .unwrap()
        .unwrap();
        let wrong_on = unique_pixel_checkbox(
            &[(130, 86, CheckboxState::On)],
            [0.0, 0.0, 400.0, 250.0],
            geometry,
            chrome(),
        )
        .unwrap()
        .unwrap();
        assert!(!original.same_control_as(wrong_on, 3.0));
    }

    #[test]
    fn pixel_control_correspondence_and_mutation_accounting_fail_closed() {
        let original = PixelCheckbox {
            screen_x: 106.0,
            screen_y: 136.0,
            window_local_x: 106.0,
            window_local_y: 86.0,
            window_frame: [0.0, 50.0, 400.0, 250.0],
            state: CheckboxState::Off,
        };
        let near = PixelCheckbox {
            window_local_x: 108.0,
            window_local_y: 84.0,
            ..original
        };
        let far = PixelCheckbox {
            window_local_x: 130.0,
            ..original
        };
        let resized = PixelCheckbox {
            window_frame: [0.0, 50.0, 430.0, 250.0],
            ..original
        };
        assert!(original.same_control_as(near, 3.0));
        assert!(!original.same_control_as(far, 3.0));
        assert!(!original.same_control_as(resized, 3.0));
        assert!(frames_agree(
            [0.0, 50.0, 400.0, 250.0],
            [0.5, 49.5, 400.5, 250.5],
            1.0
        ));
        assert!(!frames_agree(
            [0.0, 50.0, 400.0, 250.0],
            [0.0, 50.0, 405.0, 250.0],
            1.0
        ));
        assert!(remote_debugging_cleanup_required(false, true));
        assert!(!remote_debugging_cleanup_required(false, false));
    }

    #[test]
    fn pixel_checkbox_click_retries_only_the_same_control_after_it_settles() {
        let original = PixelCheckbox {
            screen_x: 106.0,
            screen_y: 136.0,
            window_local_x: 106.0,
            window_local_y: 86.0,
            window_frame: [0.0, 50.0, 400.0, 250.0],
            state: CheckboxState::Off,
        };
        let moved = PixelCheckbox {
            window_local_x: 130.0,
            ..original
        };
        let start = Instant::now();
        let settled = start + PIXEL_CHECKBOX_RETRY_SETTLE;

        // The first click needs no prior identity or settle interval.
        assert!(pixel_checkbox_click_allowed(0, None, start, None, original));
        // A swallowed click is retried once the previous click had time to land.
        assert!(!pixel_checkbox_click_allowed(
            1,
            Some(start),
            start + Duration::from_millis(200),
            Some(original),
            original
        ));
        assert!(pixel_checkbox_click_allowed(
            1,
            Some(start),
            settled,
            Some(original),
            original
        ));
        // A different control is never clicked as a retry.
        assert!(!pixel_checkbox_click_allowed(
            1,
            Some(start),
            settled,
            Some(original),
            moved
        ));
        // Retries stay bounded.
        assert!(!pixel_checkbox_click_allowed(
            PIXEL_CHECKBOX_MAX_ATTEMPTS,
            Some(start),
            settled,
            Some(original),
            original
        ));
        // Every allowed click, including the settle waits, fits the setup deadline.
        assert!(
            PIXEL_CHECKBOX_RETRY_SETTLE * u32::from(PIXEL_CHECKBOX_MAX_ATTEMPTS - 1)
                < EXISTING_PROFILE_SETUP_READY_TIMEOUT
        );
    }

    #[test]
    fn new_tab_cleanup_selects_only_the_new_tabs_close_control() {
        let before = vec![
            tree_node("AXRadioButton", Some("Original"), 10, 1),
            tree_node("AXButton", Some("Close"), 11, 2),
        ];
        let after = vec![
            tree_node("AXRadioButton", Some("Original"), 10, 1),
            tree_node("AXButton", Some("Close"), 11, 2),
            tree_node("AXRadioButton", Some("New Tab"), 20, 1),
            tree_node("AXButton", Some("Close"), 21, 2),
        ];
        assert_eq!(
            select_new_tab_close_button(&before, &after, |left, right| left == right, chrome(),)
                .unwrap(),
            Some(21)
        );
    }

    #[test]
    fn new_tab_cleanup_refuses_multiple_new_tabs() {
        let before = vec![tree_node("AXRadioButton", Some("Original"), 10, 1)];
        let after = vec![
            tree_node("AXRadioButton", Some("Original"), 10, 1),
            tree_node("AXRadioButton", Some("New Tab"), 20, 1),
            tree_node("AXButton", Some("Close"), 21, 2),
            tree_node("AXRadioButton", Some("New Tab"), 30, 1),
            tree_node("AXButton", Some("Close"), 31, 2),
        ];
        assert_eq!(
            select_new_tab_close_button(&before, &after, |left, right| left == right, chrome(),)
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn new_tab_cleanup_collapses_repeated_tab_and_close_identities() {
        let before = vec![tree_node("AXRadioButton", Some("Original"), 10, 1)];
        let after = vec![
            tree_node("AXRadioButton", Some("Original"), 110, 1),
            tree_node("AXRadioButton", Some("New Tab"), 20, 1),
            tree_node("AXButton", Some("Close"), 21, 2),
            tree_node("AXButton", Some("Close"), 121, 2),
            tree_node("AXRadioButton", Some("New Tab"), 120, 1),
            tree_node("AXButton", Some("Close"), 221, 2),
            tree_node("AXRadioButton", Some("New Tab"), 220, 1),
            tree_node("AXButton", Some("Close"), 321, 2),
            tree_node("AXRadioButton", Some("New Tab"), 320, 1),
            tree_node("AXButton", Some("Close"), 421, 2),
        ];
        assert_eq!(
            select_new_tab_close_button(
                &before,
                &after,
                |left, right| left % 100 == right % 100,
                chrome(),
            )
            .unwrap(),
            Some(21)
        );
    }

    #[test]
    fn new_tab_cleanup_refuses_distinct_close_identities() {
        let after = vec![
            tree_node("AXRadioButton", Some("New Tab"), 20, 1),
            tree_node("AXButton", Some("Close"), 21, 2),
            tree_node("AXButton", Some("Close"), 22, 2),
        ];
        let error = select_new_tab_close_button(&[], &after, |l, r| l == r, chrome()).unwrap_err();
        assert_eq!(error.code, BrowserRefusalCode::BrowserWrongTargetRefused);
        assert!(error.message.contains("multiple Close buttons"));
    }

    #[test]
    fn setup_navigation_selects_only_the_exact_omnibox_suggestion() {
        let omnibox = node(
            "AXTextField",
            Some("Address and search bar"),
            Some(chrome().setup_url),
            &["AXPress"],
        );
        let mut popup = node("AXWebArea", Some("Omnibox Popup"), None, &[]);
        popup.depth = 1;
        let mut menu = node("AXMenu", None, None, &[]);
        menu.depth = 2;
        let mut exact = node(
            "AXMenuItem",
            Some(&format!(
                "{}, press Tab then Enter to Remove Suggestion.",
                chrome().setup_url
            )),
            None,
            &["AXPress"],
        );
        exact.element_ptr = 42;
        exact.depth = 3;
        let mut search = node(
            "AXMenuItem",
            Some("chrome://inspect/#remote-debugging search, Google Search"),
            None,
            &["AXPress"],
        );
        search.depth = 3;
        let mut outside = node(
            "AXMenuItem",
            Some(chrome().setup_url),
            Some(chrome().setup_url),
            &["AXPress"],
        );
        outside.element_ptr = 99;
        outside.depth = 1;

        assert_eq!(
            exact_omnibox_suggestion(&[omnibox, popup, menu, exact, search, outside], chrome())
                .unwrap(),
            Some(42)
        );
    }

    #[test]
    fn setup_navigation_rejects_search_suggestion() {
        assert!(!is_exact_setup_suggestion(
            "chrome://inspect/#remote-debugging search, Google Search",
            chrome().setup_url
        ));
    }

    #[test]
    fn setup_navigation_refuses_multiple_exact_suggestions() {
        let first_element = ApplicationElement::new(std::process::id() as i32);
        let second_element = ApplicationElement::new(std::process::id() as i32 + 1);
        let omnibox = node(
            "AXTextField",
            Some("Address and search bar"),
            Some(chrome().setup_url),
            &["AXPress"],
        );
        let mut popup = node("AXWebArea", Some("Omnibox Popup"), None, &[]);
        popup.depth = 1;
        let mut first = node("AXMenuItem", Some(chrome().setup_url), None, &["AXPress"]);
        first.element_ptr = first_element.0 as usize;
        first.depth = 2;
        let mut second = first.clone();
        second.element_ptr = second_element.0 as usize;

        assert_eq!(
            exact_omnibox_suggestion(&[omnibox, popup, first, second], chrome())
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn setup_navigation_collapses_only_repeated_accessibility_identities() {
        let first = ApplicationElement::new(std::process::id() as i32);
        let repeated = ApplicationElement::new(std::process::id() as i32);
        let distinct = ApplicationElement::new(std::process::id() as i32 + 1);
        let mut omnibox = tree_node(
            "AXTextField",
            Some("Address and search bar"),
            first.0 as usize,
            0,
        );
        omnibox.value = Some(chrome().setup_url.into());
        let mut repeated_omnibox = omnibox.clone();
        repeated_omnibox.element_ptr = repeated.0 as usize;
        let mut nodes = vec![
            omnibox,
            repeated_omnibox,
            tree_node("AXWebArea", Some("Omnibox Popup"), first.0 as usize, 1),
            tree_node("AXMenuItem", Some(chrome().setup_url), first.0 as usize, 2),
            tree_node(
                "AXMenuItem",
                Some(chrome().setup_url),
                repeated.0 as usize,
                2,
            ),
            tree_node("AXWebArea", Some("Omnibox Popup"), repeated.0 as usize, 1),
            tree_node(
                "AXMenuItem",
                Some(chrome().setup_url),
                repeated.0 as usize,
                2,
            ),
        ];
        assert_eq!(
            exact_omnibox_suggestion(&nodes, chrome()).unwrap(),
            Some(first.0 as usize)
        );
        nodes.insert(
            5,
            tree_node(
                "AXMenuItem",
                Some(chrome().setup_url),
                distinct.0 as usize,
                2,
            ),
        );
        assert_eq!(
            exact_omnibox_suggestion(&nodes, chrome()).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn unknown_checkbox_values_refuse() {
        assert_eq!(checkbox_state(Some(false)).unwrap(), CheckboxState::Off);
        assert_eq!(checkbox_state(Some(true)).unwrap(), CheckboxState::On);
        assert_eq!(
            checkbox_state(None).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn dia_listener_state_is_unknown_unless_lsof_answers_cleanly() {
        let listing = "p4242\nf31\nn127.0.0.1:9333\n";
        assert_eq!(listener_state(Some(0), listing, "", 9333), Some(true));
        assert_eq!(listener_state(Some(0), listing, "", 9222), Some(false));
        assert_eq!(listener_state(Some(1), "", "", 9333), Some(false));
        assert_eq!(
            listener_state(Some(0), listing, "lsof: WARNING: can't stat()", 9222),
            None
        );
        assert_eq!(listener_state(Some(1), "", "lsof: WARNING", 9333), None);
        assert_eq!(listener_state(Some(1), listing, "", 9333), None);
        assert_eq!(listener_state(Some(2), "", "", 9333), None);
        assert_eq!(listener_state(None, "", "", 9333), None);
    }

    #[test]
    fn dia_window_id_requires_one_exact_scriptable_window() {
        let window = |identifier: &str| {
            let mut node = node("AXWindow", None, None, &["AXRaise"]);
            node.identifier = Some(identifier.to_owned());
            node
        };
        assert_eq!(
            dia_window_id(&[window(
                "bigBrowserWindow_59A4A2B0-899E-4D12-A680-4B3FBFFBF2A1"
            )]),
            Some("59A4A2B0-899E-4D12-A680-4B3FBFFBF2A1".to_owned())
        );
        assert_eq!(
            dia_window_id(&[window("bigBrowserWindow_x\" & quit")]),
            None
        );
        assert_eq!(
            dia_window_id(&[window("bigBrowserWindow_A"), window("bigBrowserWindow_B")]),
            None
        );
        assert_eq!(dia_window_id(&[window("otherWindow_A")]), None);
    }
}
