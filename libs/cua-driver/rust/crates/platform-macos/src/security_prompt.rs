// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who owns the window input would reach, for
//! `cua_driver_core::security_prompt`.
//!
//! Two kinds of route can reach a prompt, and each is checked where it
//! cannot be skipped:
//!
//! - Input addressed to a process (pid-routed events, AX actions, menus):
//!   the tool refuses a target pid that owns a prompt ([`refuse_pid`]).
//! - Input on the global HID queue, which WindowServer delivers to whatever
//!   is on top: every HID primitive in `crate::input` checks the screen point
//!   ([`refuse_point`]) or, for keys, the frontmost process
//!   ([`refuse_frontmost_keys`]) immediately before its first event, after any
//!   foreground activation has run. That covers every tool route and the
//!   browser setup assists.
//!
//! The call's [`PromptInput`] decision comes from the dispatch boundary
//! (`unrestricted` mode lifts the refusal, and so does Escape, which can only
//! dismiss). A press that may decline a prompt passes [`refuse_pid`] and is
//! held to the button it lands on instead: [`prove_press`] reads the addressed
//! element, [`prove_press_at`] the one at a window's point, and
//! [`refuse_point`] the one under a global pointer event.

use core_foundation::dictionary::CFDictionary;
use cua_driver_core::{
    os::Refusal,
    security_prompt::{self, AlertContent, PromptControl, PromptInput, PromptOwner},
};

use crate::{
    ax::bindings::{ancestry, AXUIElementRef, Ax},
    windows::WindowDescription,
};

/// How long one read of a prompt's accessibility may take.
const READ_TIMEOUT_SECONDS: f32 = 0.25;

/// Refuse input addressed to a window or element of `pid` when `pid` draws
/// prompts. A UserNotificationCenter target is refused whenever one of its
/// on-screen alerts asks for consent. A [`PromptInput::Decline`] press is
/// proven where its control is known.
pub fn refuse_pid(input: PromptInput, pid: i32) -> Result<(), Refusal> {
    match input {
        PromptInput::Refuse => refuse_owner(pid),
        PromptInput::Decline | PromptInput::Allow => Ok(()),
    }
}

/// Refuse a [`PromptInput::Decline`] press of `element` when `pid` draws
/// prompts and the element doesn't decline one.
pub(crate) fn prove_press(
    input: PromptInput,
    pid: i32,
    element: AXUIElementRef,
) -> Result<(), Refusal> {
    if input != PromptInput::Decline {
        return Ok(());
    }
    refuse_owner(pid).or_else(|refusal| match unsafe { element_declines(element) } {
        true => Ok(()),
        false => Err(refusal),
    })
}

/// [`prove_press`] for the element at screen point `(x, y)` of `pid`'s window.
pub(crate) fn prove_press_at(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
) -> Result<(), Refusal> {
    refuse_owner(pid).or_else(|refusal| match declines_at(pid, window_id, x, y) {
        true => Ok(()),
        false => Err(refusal),
    })
}

fn refuse_owner(pid: i32) -> Result<(), Refusal> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown().filter(|shown| shown.owned_by(pid)) {
        return Err(shown.refusal());
    }
    refuse_owner_with(
        pid,
        &Owner::of(pid),
        crate::windows::on_screen_descriptions,
        is_consent_window,
    )
}

fn refuse_owner_with(
    pid: i32,
    owner: &Owner,
    capture: impl FnOnce() -> Vec<WindowDescription>,
    mut is_consent: impl FnMut(&WindowDescription) -> bool,
) -> Result<(), Refusal> {
    let protected = match owner.kind {
        PromptOwner::None => false,
        PromptOwner::Always => true,
        PromptOwner::ConsentAlertsOnly => capture()
            .iter()
            .any(|window| window.pid == pid && owner.draws_prompt(window, &mut is_consent)),
    };
    match protected {
        true => Err(owner.refusal()),
        false => Ok(()),
    }
}

/// Refuse a global HID pointer event at screen point `(x, y)` when a
/// prompt's window covers it, unless the event is a [`PromptInput::Decline`]
/// press and the prompt's button there declines. Every on-screen prompt
/// window counts, on any layer and in any order: prompts float above app
/// windows, and a transparent overlay in front of one must not hide it.
pub fn refuse_point(input: PromptInput, x: f64, y: f64) -> Result<(), Refusal> {
    refuse_points(input, &[(x, y)])
}

/// Like [`refuse_point`], inspecting a fresh all-layer on-screen window list
/// captured earlier in the same call with no intervening sleep, warp,
/// activation, or input dispatch.
pub(crate) fn refuse_point_in(
    windows: &[WindowDescription],
    input: PromptInput,
    x: f64,
    y: f64,
) -> Result<(), Refusal> {
    if input == PromptInput::Allow {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        return shown.admit(input, x, y);
    }
    refuse_points_in_with(
        &[(x, y)],
        windows,
        Owner::of,
        is_consent_window,
        |w, x, y| input == PromptInput::Decline && declines_at(w.pid, Some(w.window_id), x, y),
    )
}

/// Like [`refuse_point`], checking every point in `points` against a single
/// fresh all-layer on-screen window snapshot (for multi-point gestures such as
/// foreground drags). Points are checked in order so an earlier point's
/// refusal takes precedence.
pub fn refuse_points(input: PromptInput, points: &[(f64, f64)]) -> Result<(), Refusal> {
    if input == PromptInput::Allow || points.is_empty() {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        return points
            .iter()
            .try_for_each(|&(x, y)| shown.admit(input, x, y));
    }
    refuse_points_with(
        points,
        crate::windows::on_screen_descriptions,
        Owner::of,
        is_consent_window,
        |w, x, y| input == PromptInput::Decline && declines_at(w.pid, Some(w.window_id), x, y),
    )
}

fn refuse_points_with(
    points: &[(f64, f64)],
    capture: impl FnOnce() -> Vec<WindowDescription>,
    owner_of: impl FnMut(i32) -> Owner,
    is_consent: impl FnMut(&WindowDescription) -> bool,
    declines: impl FnMut(&WindowDescription, f64, f64) -> bool,
) -> Result<(), Refusal> {
    if points.is_empty() {
        return Ok(());
    }
    let windows = capture();
    refuse_points_in_with(points, &windows, owner_of, is_consent, declines)
}

fn refuse_points_in_with(
    points: &[(f64, f64)],
    windows: &[WindowDescription],
    mut owner_of: impl FnMut(i32) -> Owner,
    mut is_consent: impl FnMut(&WindowDescription) -> bool,
    mut declines: impl FnMut(&WindowDescription, f64, f64) -> bool,
) -> Result<(), Refusal> {
    if points.is_empty() {
        return Ok(());
    }
    let mut owners = std::collections::HashMap::new();
    for &(x, y) in points {
        let covering = windows.iter().filter(|window| {
            let b = &window.bounds;
            x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height
        });
        for window in covering {
            let owner = owners
                .entry(window.pid)
                .or_insert_with(|| owner_of(window.pid));
            if owner.draws_prompt(window, &mut is_consent) && !declines(window, x, y) {
                return Err(owner.refusal());
            }
        }
    }
    Ok(())
}

/// Refuse global HID keys when the frontmost process draws prompts: the HID
/// queue delivers keys to it. A prompt such as SecurityAgent's password
/// sheet takes the front when it appears. UserNotificationCenter is refused
/// only while it shows a consent alert.
pub fn refuse_frontmost_keys(input: PromptInput) -> Result<(), Refusal> {
    if input == PromptInput::Allow {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        return Err(shown.refusal());
    }
    let Some(pid) = crate::apps::frontmost_pid_fresh() else {
        return Ok(());
    };
    refuse_owner(pid)
}

/// Whether the button at screen point `(x, y)` of `pid` declines its prompt.
/// With `window_id`, the button must be in that window: the prompts of one
/// process can overlap.
fn declines_at(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    /// A hit-test can return the text or image inside a button.
    const MAX_DEPTH: usize = 3;
    let Some(hit) = Ax::app_within(pid, READ_TIMEOUT_SECONDS).and_then(|app| app.at(x, y)) else {
        return false;
    };
    unsafe {
        let button = ancestry(*hit, MAX_DEPTH).find(
            |node| matches!(read_string(**node, "AXRole"), Some(Some(role)) if role == "AXButton"),
        );
        let Some(button) = button else {
            return false;
        };
        let in_window = window_id.is_none_or(|id| {
            crate::ax::exact_target::element_window_id(*button).is_some_and(|own| own.is(id))
        });
        in_window && element_declines(*button)
    }
}

/// Whether `element` is a button that declines, from a fresh read. An element
/// that can't be read does not.
///
/// # Safety
///
/// `element` must be valid.
unsafe fn element_declines(element: AXUIElementRef) -> bool {
    let read = || {
        Some(PromptControl {
            is_button: read_string(element, "AXRole")?.as_deref() == Some("AXButton"),
            closes_window: read_string(element, "AXSubrole")?.as_deref() == Some("AXCloseButton"),
            label: read_label(element)?,
        })
    };
    read().is_some_and(|control| control.declines(declining_labels()))
}

/// A button names itself by its title, else by its description (an icon-only
/// Help button).
///
/// # Safety
///
/// `element` must be valid.
unsafe fn read_label(element: AXUIElementRef) -> Option<Option<String>> {
    match read_string(element, "AXTitle")?.filter(|title| !title.trim().is_empty()) {
        Some(title) => Some(Some(title)),
        None => read_string(element, "AXDescription"),
    }
}

struct Owner {
    kind: PromptOwner,
    name: String,
}

impl Owner {
    fn of(pid: i32) -> Self {
        let bundle_id = crate::apps::bundle_id_for_pid(pid);
        let name = process_name(pid);
        Self {
            kind: security_prompt::macos_prompt_owner(bundle_id.as_deref(), name.as_deref()),
            name: name.or(bundle_id).unwrap_or_else(|| "unknown".to_owned()),
        }
    }

    /// Whether this owner's `window` is a prompt. UserNotificationCenter keeps
    /// an invisible helper window on screen that has no content to read, so it
    /// must not count as an alert that could not be read.
    fn draws_prompt(
        &self,
        window: &WindowDescription,
        is_consent: impl FnOnce(&WindowDescription) -> bool,
    ) -> bool {
        match self.kind {
            PromptOwner::None => false,
            PromptOwner::Always => true,
            PromptOwner::ConsentAlertsOnly => !window.is_invisible_helper() && is_consent(window),
        }
    }

    fn refusal(&self) -> Refusal {
        security_prompt::refusal(&self.name)
    }
}

/// The executable name of `pid`.
fn process_name(pid: i32) -> Option<String> {
    let mut buffer = [0u8; 256];
    let length = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    let name = String::from_utf8_lossy(&buffer[..length]).into_owned();
    Some(whole_name(name, || crate::windows::executable_for_pid(pid)))
}

/// `proc_name` cuts a name off after 31 bytes. The executable's path has the rest.
fn whole_name(name: String, executable: impl FnOnce() -> Option<String>) -> String {
    const CUT: usize = 31;
    if name.len() < CUT {
        return name;
    }
    executable()
        .and_then(|path| Some(path.rsplit('/').next()?.to_owned()))
        .filter(|whole| whole.starts_with(&name))
        .unwrap_or(name)
}

/// Whether UserNotificationCenter's `window` asks for consent.
fn is_consent_window(window: &WindowDescription) -> bool {
    AlertRead::of(window).asks_for_consent()
}

/// A UserNotificationCenter alert as read through accessibility.
#[derive(Debug)]
enum AlertRead {
    /// The app lists the window.
    Listed(AlertContent),
    /// The app leaves the window out of its list, but another accessibility
    /// route leads to exactly this window.
    Unlisted(AlertContent),
    /// Some part of the window can't be read.
    Unreadable,
}

impl AlertRead {
    /// A timed-out or failed read is [`AlertRead::Unreadable`]: it must not
    /// make a consent alert look like one without consent buttons.
    fn of(window: &WindowDescription) -> Self {
        use crate::ax::bindings::{
            ax_get_window_id, copy_ax_windows_or_error, is_absent_value_error,
        };
        let Some(app) = Ax::app_within(window.pid, READ_TIMEOUT_SECONDS) else {
            return Self::Unreadable;
        };
        unsafe {
            let windows = match copy_ax_windows_or_error(*app) {
                Ok(windows) => windows,
                Err(error) if is_absent_value_error(error) => Vec::new(),
                Err(_) => return Self::Unreadable,
            };
            let listed = windows
                .into_iter()
                .find(|element| ax_get_window_id(**element) == Some(window.window_id));
            match listed {
                Some(alert) => read_alert(alert).map(Self::Listed),
                None => unlisted_window(&app, window)
                    .and_then(|alert| read_alert(alert))
                    .map(Self::Unlisted),
            }
            .unwrap_or(Self::Unreadable)
        }
    }

    /// An alert the app doesn't list must be recognized as a crash alert: what
    /// is unusual about it could be more than its missing list entry.
    fn asks_for_consent(&self) -> bool {
        match self {
            Self::Listed(content) => {
                security_prompt::is_consent_alert(Some(content), consent_labels())
            }
            Self::Unlisted(content) => !security_prompt::is_crash_alert(
                Some(content),
                consent_labels(),
                crash_report_labels(),
                help_labels(),
            ),
            Self::Unreadable => true,
        }
    }
}

/// The `AXWindow` of `window` when `app` doesn't list it: the app's focused or
/// main window or one of its children, else the window around what the app
/// reports at a point inside `window`. Only an element with exactly this
/// window id counts, since an alert can cover another one.
///
/// # Safety
///
/// `app` must be the valid application element of `window.pid`.
unsafe fn unlisted_window(app: &Ax, window: &WindowDescription) -> Option<Ax> {
    use crate::ax::bindings::{ax_get_window_id, copy_app_window_by_attribute};
    const MAX_DEPTH: usize = 12;
    /// The centre, then towards each corner, where a second alert may not cover it.
    const POINTS: [(f64, f64); 5] = [(0.5, 0.5), (0.1, 0.1), (0.9, 0.1), (0.1, 0.9), (0.9, 0.9)];

    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs_f32(READ_TIMEOUT_SECONDS);
    let (pid, id, b) = (window.pid, window.window_id, &window.bounds);
    copy_app_window_by_attribute(pid, id, deadline).or_else(|| {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs_f32(READ_TIMEOUT_SECONDS);
        POINTS
            .into_iter()
            .take_while(|_| std::time::Instant::now() < deadline)
            .find_map(|(across, down)| {
                let hit = app.at(b.x + b.width * across, b.y + b.height * down)?;
                ancestry(*hit, MAX_DEPTH).find(|node| {
                    matches!(read_string(**node, "AXRole"), Some(Some(role)) if role == "AXWindow")
                        && ax_get_window_id(**node) == Some(id)
                })
            })
    })
}

/// The secure field and button titles of an alert's window, or `None` when any
/// part of it can't be read.
///
/// # Safety
///
/// `window` must be valid.
unsafe fn read_alert(window: Ax) -> Option<AlertContent> {
    const MAX_ELEMENTS: usize = 200;
    let mut pending = vec![window];
    let mut content = AlertContent::default();
    let mut visited = 0;
    while let Some(element) = pending.pop() {
        visited += 1;
        if visited > MAX_ELEMENTS {
            return None;
        }
        pending.extend(read_alert_element(*element, &mut content)?);
    }
    Some(content)
}

/// Record `element`'s part of an alert and return its children, or `None`
/// when a read failed.
///
/// # Safety
///
/// `element` must be valid.
unsafe fn read_alert_element(
    element: crate::ax::bindings::AXUIElementRef,
    content: &mut AlertContent,
) -> Option<Vec<crate::ax::bindings::Ax>> {
    use crate::ax::bindings::{elements_of, read_optional_attr};
    match read_string(element, "AXRole")?.as_deref() {
        Some("AXButton") => {
            // A button without a label stays empty, and an empty label makes
            // the alert count as consent.
            let label = read_label(element)?;
            content.button_titles.push(label.unwrap_or_default());
        }
        Some("AXTextField") => {
            content.has_secure_field |=
                read_string(element, "AXSubrole")?.as_deref() == Some("AXSecureTextField");
        }
        _ => {}
    }
    match read_optional_attr(element, "AXChildren").ok()? {
        Some(children) => elements_of(&children),
        None => Some(Vec::new()),
    }
}

/// A string attribute: `Some(None)` when the element has no such value,
/// `None` when the read failed.
pub(crate) unsafe fn read_string(
    element: crate::ax::bindings::AXUIElementRef,
    attribute: &str,
) -> Option<Option<String>> {
    use crate::ax::bindings::{read_optional_attr, string_of};
    let value = read_optional_attr(element, attribute).ok()?;
    Some(value.as_ref().and_then(string_of))
}

/// The button labels the system's consent prompts use, in every language it
/// ships: privacy (TCC) requests and local-network requests, both drawn by
/// UserNotificationCenter. Read once from the system's own string tables.
/// Empty when any table yields no labels: a missing table could hold the
/// label of the prompt on screen, so then no alert is ruled out.
fn consent_labels() -> &'static [String] {
    const TABLES: &[(&str, &[&str])] = &[
        (TCC_STRINGS, &["REQUEST_ACCESS_", "NOTIFY_BUTTON_"]),
        (NETWORK_STRINGS, &["ALLOW_BUTTON", "DONT_ALLOW_BUTTON"]),
    ];
    static LABELS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LABELS.get_or_init(|| {
        let tables: Vec<Vec<String>> = TABLES
            .iter()
            .map(|(path, keys)| button_labels(path, keys))
            .collect();
        merge_label_tables(tables)
    })
}

/// "Don't Allow" and "Cancel" as the system's prompts write them, in every
/// language it ships. A label that also agrees to a prompt in some language
/// is left out.
fn declining_labels() -> &'static [String] {
    static LABELS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LABELS.get_or_init(|| {
        let mut labels = button_labels(
            TCC_STRINGS,
            &["REQUEST_ACCESS_DENY", "REQUEST_ACCESS_DONT_ALLOW"],
        );
        labels.extend(button_labels(
            NETWORK_STRINGS,
            &["DONT_ALLOW_BUTTON", "CANCEL_BUTTON"],
        ));
        let agreeing = agreeing_labels();
        labels.retain(|label| !agreeing.contains(label));
        labels.sort();
        labels.dedup();
        labels
    })
}

fn agreeing_labels() -> Vec<String> {
    let mut labels = button_labels(
        TCC_STRINGS,
        &[
            "REQUEST_ACCESS_ALLOW",
            "REQUEST_ACCESS_FULL",
            "REQUEST_ACCESS_LIMITED",
            "REQUEST_ACCESS_ADD",
            "REQUEST_ACCESS_SESSION",
            "NOTIFY_BUTTON_",
        ],
    );
    labels.extend(button_labels(NETWORK_STRINGS, &["ALLOW_BUTTON", "OK"]));
    labels
}

/// The buttons of the system's crash alerts (Reopen, Ignore, Report…), in
/// every language it ships.
fn crash_report_labels() -> &'static [String] {
    const KEYS: &[&str] = &[
        "unexpectedly_quit_reopen_button",
        "unexpectedly_quit_ignore_button",
        "unexpectedly_quit_report_button",
    ];
    static LABELS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LABELS.get_or_init(|| {
        let languages = std::fs::read_dir(CRASH_REPORTER_RESOURCES)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|kind| kind == "lproj"));
        let mut labels: Vec<String> = languages
            .filter_map(|language| read_table(&language.join("Localizable.strings")))
            .flat_map(|table| labels_in(&table, KEYS))
            .collect();
        labels.sort();
        labels.dedup();
        labels
    })
}

/// How AppKit names an alert's "?" button, in every language it ships.
fn help_labels() -> &'static [String] {
    static LABELS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LABELS.get_or_init(|| {
        let mut labels = button_labels(HELP_STRINGS, &["Help"]);
        labels.sort();
        labels.dedup();
        labels
    })
}

const CRASH_REPORTER_RESOURCES: &str =
    "/System/Library/PrivateFrameworks/CrashReporterSupport.framework/Resources";
const HELP_STRINGS: &str =
    "/System/Library/Frameworks/AppKit.framework/Resources/HelpManager.loctable";
const TCC_STRINGS: &str =
    "/System/Library/PrivateFrameworks/TCC.framework/Resources/Localizable.loctable";
const NETWORK_STRINGS: &str =
    "/System/Library/Frameworks/NetworkExtension.framework/Resources/Localizable.loctable";

/// All labels of every table, or none when any table is empty.
fn merge_label_tables(tables: Vec<Vec<String>>) -> Vec<String> {
    if tables.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let mut labels: Vec<String> = tables.into_iter().flatten().collect();
    labels.sort();
    labels.dedup();
    labels
}

/// The labels of every language in the localized string table at `path`; see
/// [`labels_in`].
fn button_labels(path: &str, key_prefixes: &[&str]) -> Vec<String> {
    use core_foundation::base::{CFType, TCFType};
    let Some(languages) = read_table(path.as_ref()) else {
        return Vec::new();
    };
    let (_, tables) = languages.get_keys_and_values();
    tables
        .into_iter()
        .filter_map(|table| unsafe { CFType::wrap_under_get_rule(table) }.downcast())
        .flat_map(|table| labels_in(&table, key_prefixes))
        .collect()
}

/// The property list dictionary at `path`.
fn read_table(path: &std::path::Path) -> Option<CFDictionary> {
    use core_foundation::{
        base::{CFType, TCFType},
        data::CFData,
        propertylist::{create_with_data, kCFPropertyListImmutable},
    };
    let bytes = std::fs::read(path).ok()?;
    let (plist, _) =
        create_with_data(CFData::from_buffer(&bytes), kCFPropertyListImmutable).ok()?;
    unsafe { CFType::wrap_under_create_rule(plist) }.downcast()
}

/// Every short value in one language's `table` whose key starts with one of
/// `key_prefixes`.
fn labels_in(table: &CFDictionary, key_prefixes: &[&str]) -> Vec<String> {
    use core_foundation::{
        base::{CFType, TCFType},
        string::CFString,
    };
    // A label longer than this is a sentence (a prompt body), not a button.
    const MAX_LABEL_CHARS: usize = 40;

    let mut labels = Vec::new();
    let (keys, values) = table.get_keys_and_values();
    for (key, value) in keys.into_iter().zip(values) {
        let key = unsafe { CFType::wrap_under_get_rule(key) }.downcast::<CFString>();
        let value = unsafe { CFType::wrap_under_get_rule(value) }.downcast::<CFString>();
        let (Some(key), Some(value)) = (key, value) else {
            continue;
        };
        let key = key.to_string();
        let value = value.to_string();
        if key_prefixes.iter().any(|prefix| key.starts_with(prefix))
            && !value.is_empty()
            && value.chars().count() <= MAX_LABEL_CHARS
            && !value.contains("%@")
        {
            labels.push(value.trim().to_owned());
        }
    }
    labels
}

/// Test fixture: a prompt window over a screen region that also holds the
/// front, on this thread, so the HID primitives' guards can be tested
/// without a window server or a real prompt.
#[cfg(test)]
pub(crate) mod fixture {
    use super::{security_prompt, PromptInput, Refusal};
    use std::cell::Cell;

    /// The prompt's screen rectangle `(x, y, width, height)` and the pid
    /// that draws it.
    #[derive(Clone, Copy)]
    pub(crate) struct PromptShown {
        rect: Rect,
        pid: i32,
        /// Where its Cancel button is.
        cancel: Option<Rect>,
    }

    type Rect = (f64, f64, f64, f64);

    /// The pid the fixture's prompt belongs to: a value no real process has.
    pub(crate) const PROMPT_PID: i32 = i32::MAX;

    thread_local! {
        static SHOWN: Cell<Option<PromptShown>> = const { Cell::new(None) };
    }

    impl PromptShown {
        /// A prompt covering the whole screen.
        pub(crate) fn start() -> Guard {
            Self::over((f64::MIN / 2.0, f64::MIN / 2.0, f64::MAX, f64::MAX))
        }

        pub(crate) fn over(rect: (f64, f64, f64, f64)) -> Guard {
            Self::with_cancel(rect, None)
        }

        pub(crate) fn with_cancel(rect: Rect, cancel: Option<Rect>) -> Guard {
            let pid = PROMPT_PID;
            SHOWN.with(|shown| shown.set(Some(Self { rect, pid, cancel })));
            Guard
        }

        pub(super) fn owned_by(self, pid: i32) -> bool {
            self.pid == pid
        }

        pub(super) fn admit(self, input: PromptInput, x: f64, y: f64) -> Result<(), Refusal> {
            let holds = |(left, top, width, height): Rect| {
                x >= left && x < left + width && y >= top && y < top + height
            };
            let declines = input == PromptInput::Decline && self.cancel.is_some_and(holds);
            match holds(self.rect) && !declines {
                true => Err(self.refusal()),
                false => Ok(()),
            }
        }

        pub(super) fn refusal(self) -> Refusal {
            security_prompt::refusal("SecurityAgent")
        }
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            SHOWN.with(|shown| shown.set(None));
        }
    }

    pub(super) fn shown() -> Option<PromptShown> {
        SHOWN.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_not_a_prompt() {
        let pid = std::process::id() as i32;
        assert!(refuse_pid(PromptInput::Refuse, pid).is_ok());
    }

    #[test]
    fn a_prompt_owner_with_a_long_name_is_recognized() {
        let whole = whole_name("LocalAuthenticationRemoteServic".into(), || {
            Some(
                "/S/LocalAuthenticationRemoteService.xpc/Contents/MacOS/\
                 LocalAuthenticationRemoteService"
                    .into(),
            )
        });
        let kind = security_prompt::macos_prompt_owner(None, Some(&whole));
        assert_eq!(kind, PromptOwner::Always);
        // A short name is whole, so its path is not read.
        assert_eq!(whole_name("coreautha".into(), || panic!()), "coreautha");
        let gone = "a".repeat(31);
        assert_eq!(whole_name(gone.clone(), || None), gone);
    }

    #[test]
    fn the_system_consent_labels_include_allow_and_dont_allow() {
        // Read from the OS's own tables; English must be among the languages.
        let labels = consent_labels();
        assert!(
            labels.iter().any(|known| known == "Allow"),
            "Allow in {labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|known| known == "Don’t Allow" || known == "Don't Allow"),
            "Don’t Allow or Don't Allow in {labels:?}"
        );
        for not_consent in ["Ignore", "Report…", "OK", "Cancel"] {
            assert!(
                !labels.iter().any(|known| known == not_consent),
                "{not_consent} is not a consent label"
            );
        }
    }

    #[test]
    fn the_system_declining_labels_never_agree() {
        let labels = declining_labels();
        for known in ["Don’t Allow", "Cancel"] {
            assert!(labels.iter().any(|label| label == known), "{known}");
        }
        let button = |label: String| PromptControl {
            is_button: true,
            closes_window: false,
            label: Some(label),
        };
        for label in agreeing_labels() {
            let control = button(label);
            assert!(!control.declines(labels), "{control:?}");
        }
    }

    #[test]
    fn a_declining_press_reaches_only_the_button_that_declines() {
        let _prompt = fixture::PromptShown::with_cancel(
            (0.0, 0.0, 100.0, 100.0),
            Some((10.0, 80.0, 30.0, 10.0)),
        );
        let (cancel, allow) = ((20.0, 85.0), (70.0, 85.0));
        let press = |input, (x, y): (f64, f64)| {
            assert_eq!(
                refuse_point(input, x, y).is_ok(),
                refuse_point_in(&[], input, x, y).is_ok()
            );
            refuse_point(input, x, y).is_ok()
        };
        assert!(press(PromptInput::Decline, cancel));
        assert!(!press(PromptInput::Decline, allow));
        assert!(!press(PromptInput::Refuse, cancel));
        assert!(press(PromptInput::Allow, allow));
        assert!(
            refuse_frontmost_keys(PromptInput::Decline).is_err(),
            "only Escape is a key that declines, and it is allowed outright"
        );
    }

    #[test]
    fn a_press_without_a_readable_button_is_refused() {
        let _prompt = fixture::PromptShown::start();
        let pid = fixture::PROMPT_PID;
        assert!(prove_press(PromptInput::Decline, pid, std::ptr::null_mut()).is_err());
        assert!(prove_press_at(pid, Some(1), 5.0, 5.0).is_err());
        let own = std::process::id() as i32;
        assert!(prove_press_at(own, Some(1), 5.0, 5.0).is_ok());
    }

    /// Live, read-only check of the prompts on this desktop: prints how each
    /// on-screen window of a prompt owner is classified and whether a HID
    /// pointer event at its centre would be refused. Sends no input. Run by
    /// hand with `cargo test -p platform-macos --lib -- --ignored
    /// on_screen_prompts --nocapture`.
    #[test]
    #[ignore = "reads the live desktop's prompt windows"]
    fn on_screen_prompts_are_classified() {
        for window in crate::windows::on_screen_descriptions() {
            let owner = Owner::of(window.pid);
            let consent = match owner.kind {
                PromptOwner::None => continue,
                PromptOwner::Always => None,
                PromptOwner::ConsentAlertsOnly => {
                    if window.is_invisible_helper() {
                        println!("window {} is an invisible helper", window.window_id);
                        continue;
                    }
                    let read = AlertRead::of(&window);
                    let consent = read.asks_for_consent();
                    Some((read, consent))
                }
            };
            let b = &window.bounds;
            let refused = refuse_point(
                PromptInput::Refuse,
                b.x + b.width / 2.0,
                b.y + b.height / 2.0,
            )
            .err()
            .map(|refusal| refusal.to_string());
            if consent.is_none() || consent.as_ref().is_some_and(|(_, consent)| *consent) {
                assert!(
                    refused.is_some(),
                    "prompt window {} not refused",
                    window.window_id
                );
            }
            assert!(refuse_point(PromptInput::Allow, b.x + 1.0, b.y + 1.0).is_ok());
            println!(
                "{} window {} layer {} {:?} centre refused by {:?}",
                owner.name, window.window_id, window.layer, consent, refused
            );
        }
    }

    fn alert(buttons: &[&str], has_secure_field: bool) -> AlertContent {
        AlertContent {
            has_secure_field,
            button_titles: buttons.iter().map(|title| (*title).to_owned()).collect(),
        }
    }

    #[test]
    fn the_system_crash_labels_are_no_consent_labels() {
        // Read from the OS's own tables.
        for known in ["Reopen", "Ignore", "Report…", "Ignorieren"] {
            assert!(
                crash_report_labels().iter().any(|label| label == known),
                "{known} in {:?}",
                crash_report_labels()
            );
        }
        for known in ["Help", "Hilfe"] {
            assert!(help_labels().iter().any(|label| label == known), "{known}");
        }
        for label in [
            "Allow",
            "Don’t Allow",
            "OK",
            "Continue",
            "Open System Settings",
        ] {
            assert!(!crash_report_labels().iter().any(|known| known == label));
            assert!(!help_labels().iter().any(|known| known == label));
        }
    }

    #[test]
    fn a_crash_alert_asks_for_no_consent_whether_or_not_the_app_lists_it() {
        for buttons in [
            &["Reopen", "Ignore", "Report…", "Help"][..],
            &["Help", "Ignore", "Report…"],
            &["Ignore", "Report…"],
        ] {
            assert!(!AlertRead::Listed(alert(buttons, false)).asks_for_consent());
            assert!(!AlertRead::Unlisted(alert(buttons, false)).asks_for_consent());
        }
    }

    #[test]
    fn consent_and_unreadable_alerts_stay_prompts_on_every_route() {
        assert!(AlertRead::Unreadable.asks_for_consent());
        for (buttons, secure) in [
            (&["Don’t Allow", "Allow"][..], false),
            (&["Ignore", "Allow"], false),
            (&["Ignore", "Report…"], true),
            (&["Ignore", ""], false),
            (&[], false),
        ] {
            assert!(AlertRead::Listed(alert(buttons, secure)).asks_for_consent());
            assert!(AlertRead::Unlisted(alert(buttons, secure)).asks_for_consent());
        }
        // An unlisted alert that is not recognized is a prompt.
        for buttons in [&["OK"][..], &["Ignore", "Open System Settings"], &["Help"]] {
            assert!(AlertRead::Unlisted(alert(buttons, false)).asks_for_consent());
        }
        // No such process: nothing can be read.
        let gone = crate::windows::fixture(1, i32::MAX, 8, [0.0, 0.0, 420.0, 180.0]);
        assert!(matches!(AlertRead::of(&gone), AlertRead::Unreadable));
    }

    #[test]
    fn the_notification_centers_invisible_helper_is_not_an_unreadable_alert() {
        use crate::windows::fixture as window;
        const PID: i32 = 40;
        const CRASH: u32 = 1;
        let owner = |kind| Owner {
            kind,
            name: "UserNotificationCenter".to_owned(),
        };
        // Only the crash alert reads as one; everything else can't be read.
        let refused = |kind, windows: &[WindowDescription]| {
            let is_consent = |window: &WindowDescription| window.window_id != CRASH;
            let by_pid = refuse_owner_with(PID, &owner(kind), || windows.to_vec(), is_consent);
            let by_point = refuse_points_in_with(
                &[(2.0, 2.0)],
                windows,
                |_| owner(kind),
                is_consent,
                |_, _, _| false,
            );
            (by_pid.is_err(), by_point.is_err())
        };
        let crash = window(CRASH, PID, 8, [0.0, 0.0, 420.0, 180.0]);
        let mut helper = window(2, PID, 8, [0.0, 0.0, 4.0, 4.0]);
        helper.alpha = 0.0;
        let alerts = PromptOwner::ConsentAlertsOnly;
        assert_eq!(
            refused(alerts, &[helper.clone(), crash.clone()]),
            (false, false)
        );
        // A second alert that can't be read, even while it fades in, refuses.
        let mut fading = window(3, PID, 8, [0.0, 0.0, 420.0, 180.0]);
        assert_eq!(
            refused(alerts, &[helper.clone(), crash.clone(), fading.clone()]),
            (true, true)
        );
        fading.alpha = 0.0;
        assert_eq!(refused(alerts, &[crash, fading]), (true, true));
        // Every window of the other prompt owners counts, helpers too.
        assert_eq!(refused(PromptOwner::Always, &[helper]), (true, true));
    }

    #[test]
    fn one_unreadable_label_table_rules_out_nothing() {
        let tcc = vec!["Allow".to_owned()];
        let network = vec!["Allow".to_owned(), "Don’t Allow".to_owned()];
        assert_eq!(
            merge_label_tables(vec![tcc.clone(), network.clone()]),
            vec!["Allow".to_owned(), "Don’t Allow".to_owned()]
        );
        assert!(merge_label_tables(vec![tcc, Vec::new()]).is_empty());
        assert!(merge_label_tables(vec![Vec::new(), network]).is_empty());
    }

    #[test]
    fn refuse_points_scans_once_checks_all_layers_and_preserves_order() {
        use crate::windows::WindowBounds;
        let win = |id, pid, layer, x, y, width, height, alpha| WindowDescription {
            window_id: id,
            pid,
            app_name: format!("App{id}"),
            title: String::new(),
            bounds: WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer,
            is_on_screen: true,
            alpha,
        };
        let owner = |pid| match pid {
            10 => Owner {
                kind: PromptOwner::None,
                name: "Overlay".to_owned(),
            },
            20 => Owner {
                kind: PromptOwner::Always,
                name: "SecurityAgent".to_owned(),
            },
            30 => Owner {
                kind: PromptOwner::Always,
                name: "coreautha".to_owned(),
            },
            40 => Owner {
                kind: PromptOwner::ConsentAlertsOnly,
                name: "UserNotificationCenter".to_owned(),
            },
            _ => Owner {
                kind: PromptOwner::None,
                name: "Other".to_owned(),
            },
        };

        // Empty points list skips capture completely.
        assert!(refuse_points_with(
            &[],
            || panic!("empty points must not capture"),
            owner,
            |_| false,
            |_, _, _| false,
        )
        .is_ok());

        // Allow skips capture completely.
        assert!(refuse_points(PromptInput::Allow, &[(50.0, 50.0), (250.0, 50.0)]).is_ok());

        // Two safe points scan once and memoize Owner::of per pid.
        let mut captures = 0usize;
        let mut owner_calls = 0usize;
        let res = refuse_points_with(
            &[(50.0, 50.0), (80.0, 80.0)],
            || {
                captures += 1;
                vec![win(1, 10, 0, 0.0, 0.0, 200.0, 200.0, 1.0)]
            },
            |pid| {
                owner_calls += 1;
                owner(pid)
            },
            |_| false,
            |_, _, _| false,
        );
        assert!(res.is_ok());
        assert_eq!(captures, 1);
        assert_eq!(owner_calls, 1);

        // Second point landing on a floating high-layer prompt behind a
        // transparent overlay is still refused in a single scan.
        let mut captures = 0usize;
        let err = refuse_points_with(
            &[(10.0, 10.0), (250.0, 50.0)],
            || {
                captures += 1;
                vec![
                    win(1, 10, 2000, 0.0, 0.0, 400.0, 400.0, 0.0),
                    win(2, 20, 1000, 200.0, 0.0, 100.0, 100.0, 1.0),
                ]
            },
            owner,
            |_| false,
            |_, _, _| false,
        )
        .unwrap_err();
        assert_eq!(captures, 1);
        assert!(err.to_string().contains("SecurityAgent"), "{err}");

        // Earlier point's refusal takes precedence over a later point's refusal.
        let err = refuse_points_with(
            &[(50.0, 50.0), (250.0, 50.0)],
            || {
                vec![
                    win(2, 20, 1000, 0.0, 0.0, 100.0, 100.0, 1.0),
                    win(3, 30, 1000, 200.0, 0.0, 100.0, 100.0, 1.0),
                ]
            },
            owner,
            |_| false,
            |_, _, _| false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SecurityAgent"), "{err}");

        // ConsentAlertsOnly checks is_consent per window.
        let err = refuse_points_with(
            &[(50.0, 50.0), (250.0, 50.0)],
            || {
                vec![
                    win(4, 40, 25, 0.0, 0.0, 100.0, 100.0, 1.0),
                    win(5, 40, 25, 200.0, 0.0, 100.0, 100.0, 1.0),
                ]
            },
            owner,
            |window| window.pid == 40 && window.window_id == 5,
            |_, _, _| false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("UserNotificationCenter"), "{err}");
    }

    #[test]
    fn refuse_point_in_checks_precaptured_windows_and_respects_allow_and_fixture() {
        use crate::windows::WindowBounds;
        let prompt_win = WindowDescription {
            window_id: 7,
            pid: 20,
            app_name: "SecurityAgent".into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 1000,
            is_on_screen: true,
            alpha: 1.0,
        };
        let owner = |pid| match pid {
            20 => Owner {
                kind: PromptOwner::Always,
                name: "SecurityAgent".to_owned(),
            },
            _ => Owner {
                kind: PromptOwner::None,
                name: "Other".to_owned(),
            },
        };
        let err = refuse_points_in_with(
            &[(50.0, 50.0)],
            std::slice::from_ref(&prompt_win),
            owner,
            |_| false,
            |_, _, _| false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SecurityAgent"), "{err}");
        assert!(refuse_points_in_with(
            &[(150.0, 50.0)],
            &[prompt_win],
            owner,
            |_| false,
            |_, _, _| false
        )
        .is_ok());

        // Fixture prompt on the current thread is enforced by refuse_point_in,
        // while PromptInput::Allow bypasses it.
        let _guard = fixture::PromptShown::over((10.0, 10.0, 50.0, 50.0));
        let refused = refuse_point_in(&[], PromptInput::Refuse, 25.0, 25.0).unwrap_err();
        assert!(refused.to_string().contains("SecurityAgent"), "{refused}");
        assert!(refuse_point_in(&[], PromptInput::Refuse, 90.0, 90.0).is_ok());
        assert!(refuse_point_in(&[], PromptInput::Allow, 25.0, 25.0).is_ok());
    }
}
