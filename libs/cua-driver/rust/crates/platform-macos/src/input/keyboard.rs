// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background keyboard synthesis via SLEventPostToPid (SkyLight SPI),
//! with fallback to the public CGEvent::post_to_pid.

use core_graphics::{
    event::{CGEvent, CGEventFlags},
    event_source::CGEventSource,
};
use cua_driver_core::{desktop_state::Dispatch, os::Refusal, security_prompt::PromptInput};
use foreign_types::ForeignType;
use std::sync::{Arc, Mutex};

use super::{input_source, source::agent_event_source};

const SCREEN_SHARING_BUNDLE_ID: &str = "com.apple.ScreenSharing";
const IOS_SIMULATOR_BUNDLE_ID: &str = "com.apple.iphonesimulator";
const SHIFT_KEY_CODE: u16 = 56;

/// Default key down→up gap and inter-key pacing.
pub(crate) const DEFAULT_KEY_GAP: std::time::Duration = std::time::Duration::from_millis(8);

/// Key down→up gap and inter-key pacing: `DEFAULT_KEY_GAP`, or the
/// host's `CUA_DRIVER_KEY_GAP_MS` clamped by `cua_driver_core::pacing`.
fn key_gap() -> std::time::Duration {
    cua_driver_core::pacing::key_gap_from_env(DEFAULT_KEY_GAP)
}

fn key_gap_sleep() {
    std::thread::sleep(key_gap());
}

/// Whether `pid` is Apple's Screen Sharing client.
pub fn is_screen_sharing_pid(pid: i32) -> bool {
    key_forwarder_for_pid(pid) == Some(KeyForwarder::ScreenSharing)
}

/// An app that sends physical keycodes on to another system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyForwarder {
    ScreenSharing,
    IosSimulator,
}

impl KeyForwarder {
    /// Background events carry no physical keycodes.
    pub(crate) fn refusal(self) -> Refusal {
        let (app, reason) = match self {
            Self::ScreenSharing => ("Screen Sharing", "SCREEN_SHARING_REQUIRES_FOREGROUND_HID"),
            Self::IosSimulator => ("the iOS Simulator", "IOS_SIMULATOR_REQUIRES_FOREGROUND_HID"),
        };
        Refusal::background(format!(
            "{app} forwards physical keycodes, which background events do not carry"
        ))
        .reason(reason)
    }
}

/// The apps that send physical keycodes on to another system. A Unicode string
/// is attached to a synthetic keycode-0 event, so ordinary PID-routed text
/// arrives there as repeated A keys: `abc` typed into an iOS app in Xcode's
/// Simulator became `Aaa`, or `ㅁㅁㅁ` on a Korean guest keyboard.
fn key_forwarder_for_bundle_id(bundle_id: &str) -> Option<KeyForwarder> {
    match bundle_id {
        SCREEN_SHARING_BUNDLE_ID => Some(KeyForwarder::ScreenSharing),
        IOS_SIMULATOR_BUNDLE_ID => Some(KeyForwarder::IosSimulator),
        _ => None,
    }
}

/// The key forwarder `pid` is, if any.
pub fn key_forwarder_for_pid(pid: i32) -> Option<KeyForwarder> {
    crate::apps::bundle_id_for_pid(pid)
        .as_deref()
        .and_then(key_forwarder_for_bundle_id)
}

/// Press and release a single key, delivered to `pid` without stealing focus.
pub fn press_key(pid: i32, key: &str, modifiers: &[&str]) -> anyhow::Result<()> {
    press_key_while(pid, key, modifiers, || true).map(|_| ())
}

/// Like [`press_key`], skipping the `PanelRoute::find` lookup when the caller
/// already checked whether the addressed window routes to a panel service.
pub fn press_key_direct(pid: i32, key: &str, modifiers: &[&str]) -> anyhow::Result<()> {
    press_key_direct_while(pid, key, modifiers, || true).map(|_| ())
}

/// [`press_key`], with `may_send` checked once both events are built,
/// immediately before key-down goes out. `Ok(false)` when it refused and
/// nothing was sent; once key-down is out, key-up always follows.
pub fn press_key_while(
    pid: i32,
    key: &str,
    modifiers: &[&str],
    may_send: impl FnOnce() -> bool,
) -> anyhow::Result<bool> {
    // A sheet that the Open and Save Panel Service draws takes its keys in
    // that process, not in the app that owns the frame.
    let pid =
        crate::windows::PanelRoute::find(pid, None, true).map_or(pid, |route| route.recipient);
    press_key_direct_while(pid, key, modifiers, may_send)
}

fn press_key_direct_while(
    pid: i32,
    key: &str,
    modifiers: &[&str],
    may_send: impl FnOnce() -> bool,
) -> anyhow::Result<bool> {
    // Handle "+" / "plus" → Shift+= (US keyboard layout).
    let (key_code, flags) = if key == "+" || key.to_lowercase() == "plus" {
        (
            target_key_code(pid, "=", modifiers)?,
            modifier_flags(modifiers) | modifier_flags(&["shift"]),
        )
    } else {
        (
            target_key_code(pid, key, modifiers)?,
            modifier_flags(modifiers),
        )
    };

    let [down, up] = pid_key_press(key_code, flags);
    let source = agent_event_source()?;
    let (down, up) = (
        key_event_with_source(&source, down.0, down.1, down.2)?,
        key_event_with_source(&source, up.0, up.1, up.2)?,
    );
    send_press(pid, &down, &up, may_send)
}

/// Post one key press to `pid`, unless `may_send` refuses it.
fn send_press(
    pid: i32,
    down: &CGEvent,
    up: &CGEvent,
    may_send: impl FnOnce() -> bool,
) -> anyhow::Result<bool> {
    if !may_send() {
        return Ok(false);
    }
    Dispatch::current().admit()?;
    post_keyboard_event(pid, down);
    key_gap_sleep();
    post_keyboard_event(pid, up);
    Ok(true)
}

/// The virtual key a control character in typed text stands for.
///
/// Typed text is otherwise sent as a Unicode payload on key code 0 (the A
/// key). For `\n`, `\r` and `\t` that is not a key press at all: Chrome's
/// omnibox ignored the `\n` of `file:///…log\n` and never navigated (bench
/// CDB-G04, CUA-1223), and LibreOffice did not commit a Name Box entry.
/// These are sent as the real Return and Tab keys instead.
fn control_key_for_char(ch: char) -> Option<u16> {
    match ch {
        '\n' | '\r' => key_name_to_code("return").ok(),
        '\t' => key_name_to_code("tab").ok(),
        _ => None,
    }
}

/// The down/up pair that types `ch`: its control key when it has one,
/// otherwise a Unicode payload on key code 0. Flags are always zero: Chrome
/// reads the flags field to infer modifier state, and without this an
/// uppercase char (e.g. 'E') is seen as Shift+e and the modifier leaks into
/// the next character (Swift fix: event.flags = []).
fn char_key_events(source: &CGEventSource, ch: char) -> anyhow::Result<(CGEvent, CGEvent)> {
    match control_key_for_char(ch) {
        Some(code) => key_events(source, code, None),
        None => key_events(source, 0, Some(ch.encode_utf8(&mut [0; 4]))),
    }
}

fn key_events(
    source: &CGEventSource,
    key_code: u16,
    payload: Option<&str>,
) -> anyhow::Result<(CGEvent, CGEvent)> {
    let make = |down: bool| -> anyhow::Result<CGEvent> {
        let event = CGEvent::new_keyboard_event(source.clone(), key_code, down)
            .map_err(|_| anyhow::anyhow!("CGEvent keyboard event failed"))?;
        if let Some(payload) = payload {
            event.set_string(payload);
        }
        event.set_flags(CGEventFlags::CGEventFlagNull);
        Ok(event)
    };
    Ok((make(true)?, make(false)?))
}

/// Most UTF-16 units one keyboard event may carry
/// (`CGEventKeyboardSetUnicodeString` documents a 20-unit ceiling).
pub const MAX_UNICODE_UNITS_PER_EVENT: usize = 16;

/// One keyboard event pair of batched typing.
#[derive(Debug, PartialEq, Eq)]
pub enum TypingChunk<'a> {
    /// Plain text carried as one Unicode payload on a single key pair.
    Text(&'a str),
    /// A control character sent as its real Return/Tab key.
    Control(char),
    /// A Windows line ending, `\r\n`: two characters for one real Return.
    CrLf,
}

impl TypingChunk<'_> {
    /// How many characters of the typed text this press stands for.
    fn chars(&self) -> usize {
        match self {
            Self::Text(run) => run.chars().count(),
            Self::Control(_) => 1,
            Self::CrLf => 2,
        }
    }

    /// The down/up pair that types this chunk.
    fn events(&self, source: &CGEventSource) -> anyhow::Result<(CGEvent, CGEvent)> {
        match *self {
            Self::Text(run) => key_events(source, 0, Some(run)),
            Self::Control(ch) => char_key_events(source, ch),
            Self::CrLf => char_key_events(source, '\n'),
        }
    }
}

/// Split `text` into the fewest key-event pairs: runs of ordinary characters
/// of at most [`MAX_UNICODE_UNITS_PER_EVENT`] UTF-16 units (never splitting a
/// character), with each line ending and `\t` kept as its own real key press.
pub fn plan_chunks(text: &str) -> Vec<TypingChunk<'_>> {
    plan_chunks_within(text, MAX_UNICODE_UNITS_PER_EVENT)
}

/// [`plan_chunks`] with one character in each chunk.
fn plan_single_characters(text: &str) -> Vec<TypingChunk<'_>> {
    plan_chunks_within(text, 1)
}

/// A character longer than `most_units` gets a chunk of its own.
fn plan_chunks_within(text: &str, most_units: usize) -> Vec<TypingChunk<'_>> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut units = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if control_key_for_char(ch).is_some() {
            if start < i {
                chunks.push(TypingChunk::Text(&text[start..i]));
            }
            let crlf = ch == '\r' && chars.next_if(|&(_, next)| next == '\n').is_some();
            chunks.push(if crlf {
                TypingChunk::CrLf
            } else {
                TypingChunk::Control(ch)
            });
            start = chars.peek().map_or(text.len(), |&(next, _)| next);
            units = 0;
            continue;
        }
        let n = ch.len_utf16();
        if units > 0 && units + n > most_units {
            chunks.push(TypingChunk::Text(&text[start..i]));
            start = i;
            units = 0;
        }
        units += n;
    }
    if start < text.len() {
        chunks.push(TypingChunk::Text(&text[start..]));
    }
    chunks
}

/// The down and up events of a background PID-routed key press, with their
/// flags.
///
/// The key-up omits Command. A Mac Catalyst app that is not frontmost drops a
/// PID-routed key-up that carries Command, so UIKit keeps the key held and
/// repeats its key command until another key event arrives. Command matters
/// only on the key-down, where key commands match it.
fn pid_key_press(key_code: u16, flags: CGEventFlags) -> [(u16, bool, CGEventFlags); 2] {
    [
        (key_code, true, flags),
        (key_code, false, flags & !CGEventFlags::CGEventFlagCommand),
    ]
}

/// [`type_text_while`] that always emits one character per event pair, even
/// when `inter_char_delay_ms == 0`.
///
/// Every printable character is carried via `CGEventKeyboardSetUnicodeString`
/// on key code 0 with zero modifier flags, and line endings and `\t` remain
/// real Return and Tab keys (see [`char_key_events`]). Using an explicit Unicode
/// string instead of a bare virtual key code keeps active macOS input methods
/// (such as Pinyin, Japanese, and Korean) from composing or converting ASCII
/// text, stays independent of the active keyboard layout, and avoids the
/// bare-keycode drops observed after a Chromium window has been frontmost and
/// returned to the background. Sending one character per event pair also keeps
/// BMP characters out of Chromium's multi-UTF-16-unit `ImeCommitText` path in
/// `RenderWidgetHostViewCocoa`, which drops batches while the browser is not
/// frontmost, so they are forwarded as `kChar` key events instead.
pub fn type_text_while_chars(
    pid: i32,
    text: &str,
    inter_char_delay_ms: u64,
    may_send: impl FnMut() -> bool,
) -> anyhow::Result<usize> {
    send_chunks(
        pid,
        plan_single_characters(text),
        inter_char_delay_ms,
        may_send,
    )
}

/// Press `chunks` in order until `may_send` refuses one. Returns how many
/// characters of the text they came from were sent.
fn send_chunks(
    pid: i32,
    chunks: Vec<TypingChunk<'_>>,
    inter_char_delay_ms: u64,
    mut may_send: impl FnMut() -> bool,
) -> anyhow::Result<usize> {
    let source = agent_event_source()?;
    let mut sent = 0;
    for chunk in chunks {
        let (down, up) = chunk.events(&source)?;
        if !send_press(pid, &down, &up, &mut may_send)? {
            return Ok(sent);
        }
        if inter_char_delay_ms == 0 {
            key_gap_sleep();
        } else {
            // Additional inter-character delay on top of the internal key gap.
            std::thread::sleep(std::time::Duration::from_millis(inter_char_delay_ms));
        }
        sent += chunk.chars();
    }
    Ok(sent)
}

/// Type a string character-by-character to `pid`.
pub fn type_text(pid: i32, text: &str) -> anyhow::Result<()> {
    type_text_while_chars(pid, text, 0, || true).map(drop)
}

/// Type a string to `pid`, `inter_char_delay_ms` apart, or in the batches of
/// [`plan_chunks`] when that is zero.
pub fn type_text_with_delay(pid: i32, text: &str, inter_char_delay_ms: u64) -> anyhow::Result<()> {
    type_text_while(pid, text, inter_char_delay_ms, || true).map(drop)
}

/// [`type_text_with_delay`] that asks `may_send` before every key press (each
/// batched chunk, or each paced character), and stops at the first `false`.
/// Returns how many characters were sent.
pub fn type_text_while(
    pid: i32,
    text: &str,
    inter_char_delay_ms: u64,
    may_send: impl FnMut() -> bool,
) -> anyhow::Result<usize> {
    if inter_char_delay_ms > 0 {
        return type_text_while_chars(pid, text, inter_char_delay_ms, may_send);
    }
    send_chunks(pid, plan_chunks(text), 0, may_send)
}

/// Press and release one key on the global HID queue.
///
/// This is reserved for an explicitly approved, bounded foreground assist.
/// Callers must prove and temporarily activate the exact target window before
/// invoking it; unlike the PID-routed helpers above, the HID queue itself has
/// no process addressing.
pub fn press_key_global(prompt: PromptInput, key: &str, modifiers: &[&str]) -> anyhow::Result<()> {
    crate::security_prompt::refuse_frontmost_keys(prompt)?;

    // The HID queue reaches the frontmost app, which may be Screen Sharing.
    let key_code = target_key_code(crate::apps::frontmost_pid(), key, modifiers)?;
    with_global_modifier_keys(modifiers, |flags| {
        post_global_key(key_code, true, flags)?;
        key_gap_sleep();
        post_global_key(key_code, false, flags)
    })
}

/// The distinct modifier keys among `modifiers`, in caller order.
fn modifier_keys(modifiers: &[&str]) -> Vec<(u16, CGEventFlags)> {
    let mut keys = Vec::new();
    for key in modifiers
        .iter()
        .filter_map(|m| modifier_key_code_and_flag(m))
    {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Hold physical modifier keys around one gesture, then release them in
/// reverse order even when the gesture fails.
///
/// A flag-only event can leave the HID modifier state latched on macOS, and
/// mouse-event flag bits alone are not a sufficient physical-modifier model for
/// every AppKit host (Finder's collection views are a notable example), so each
/// modifier is a real key transition carrying the flags held so far. The gesture
/// receives the flags its own events must carry.
///
/// The keys go to the global HID queue, so this is only safe inside an
/// exact-window foreground activation guard.
pub(super) fn with_global_modifier_keys<T>(
    modifiers: &[&str],
    gesture: impl FnOnce(CGEventFlags) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let keys = modifier_keys(modifiers);
    let mut flags = CGEventFlags::CGEventFlagNull;
    let mut held = 0;
    let pressed = keys.iter().try_for_each(|&(code, flag)| {
        post_global_key(code, true, flags | flag)?;
        flags |= flag;
        held += 1;
        key_gap_sleep();
        Ok(())
    });
    let result = pressed.and_then(|()| gesture(flags));
    for &(code, flag) in keys[..held].iter().rev() {
        flags.remove(flag);
        let _ = post_global_key(code, false, flags);
        key_gap_sleep();
    }
    result
}

/// Hand one key event to the global HID queue.
fn post_hid_key(event: &CGEvent) {
    #[cfg(test)]
    if hid_sink::record() {
        return;
    }
    event.post(core_graphics::event::CGEventTapLocation::HID);
    crate::apps::invalidate_frontmost_pid_cache();
}

/// Test seam for [`post_hid_key`]: while a [`hid_sink::Capture`] is live on
/// this thread, key events are counted instead of posted.
#[cfg(test)]
pub(crate) mod hid_sink {
    use std::cell::Cell;

    thread_local! {
        static POSTED: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(crate) struct Capture;

    impl Capture {
        pub(crate) fn start() -> Self {
            POSTED.with(|posted| posted.set(Some(0)));
            Self
        }

        pub(crate) fn posted(&self) -> usize {
            POSTED.with(|posted| posted.get().unwrap_or(0))
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            POSTED.with(|posted| posted.set(None));
        }
    }

    pub(super) fn record() -> bool {
        POSTED.with(|posted| match posted.get() {
            Some(count) => {
                posted.set(Some(count + 1));
                true
            }
            None => false,
        })
    }
}

fn post_global_key(key_code: u16, key_down: bool, flags: CGEventFlags) -> anyhow::Result<()> {
    if key_down {
        Dispatch::current().admit()?;
    }
    post_hid_key(&key_event(key_code, key_down, flags)?);
    Ok(())
}

fn modifier_key_code_and_flag(modifier: &str) -> Option<(u16, CGEventFlags)> {
    match modifier.to_lowercase().as_str() {
        "cmd" | "command" | "super" | "meta" | "win" => {
            Some((55, CGEventFlags::CGEventFlagCommand))
        }
        "shift" => Some((56, CGEventFlags::CGEventFlagShift)),
        "option" | "alt" => Some((58, CGEventFlags::CGEventFlagAlternate)),
        "ctrl" | "control" => Some((59, CGEventFlags::CGEventFlagControl)),
        "fn" => Some((63, CGEventFlags::CGEventFlagSecondaryFn)),
        _ => None,
    }
}

/// Type Unicode text into the frontmost application through the global HID
/// queue. This is the desktop-scope counterpart to PID-routed `type_text` and
/// mirrors computer-server's frontmost pynput typing behavior.
pub fn type_text_global(
    prompt: PromptInput,
    text: &str,
    inter_char_delay_ms: u64,
) -> anyhow::Result<()> {
    crate::security_prompt::refuse_frontmost_keys(prompt)?;

    let source = agent_event_source()?;
    for chunk in plan_single_characters(text) {
        let (down, up) = chunk.events(&source)?;
        Dispatch::current().admit()?;
        post_hid_key(&down);
        key_gap_sleep();
        post_hid_key(&up);
        std::thread::sleep(std::time::Duration::from_millis(inter_char_delay_ms).max(key_gap()));
    }
    Ok(())
}

/// Type ASCII text through the global HID queue as physical US-keyboard
/// transitions.
///
/// This is reserved for a caller that has guarded the exact target with
/// `ForegroundHold`. Remote-input clients such as Screen
/// Sharing forward virtual keycodes and modifier transitions, not the Unicode
/// payload carried by keycode 0, so the ordinary text synthesis path cannot be
/// used for them.
pub fn type_text_physical_global(
    prompt: PromptInput,
    text: &str,
    inter_char_delay_ms: u64,
) -> anyhow::Result<()> {
    crate::security_prompt::refuse_frontmost_keys(prompt)?;

    // Validate the complete payload before posting its first event. A string
    // containing an unsupported character must fail without partially typing.
    let event_groups = plan_physical_keys(text)?;
    for events in event_groups {
        let native_events = events
            .iter()
            .map(|event| create_bare_keyboard_event(event.key_code, event.key_down))
            .collect::<anyhow::Result<Vec<_>>>()?;
        post_chord(&native_events)?;
        let extra = std::time::Duration::from_millis(inter_char_delay_ms).saturating_sub(key_gap());
        if !extra.is_zero() {
            std::thread::sleep(extra);
        }
    }
    Ok(())
}

/// Send a physical key chord as the virtual-key transition sequence Apple
/// documents for `CGEventCreateKeyboardEvent`: NULL source, modifier downs,
/// base down/up, then modifier ups in reverse order.
///
/// Each transition also carries the chord's accumulated `CGEventFlags`, as the
/// PID-routed and global rungs do. A keyboard event created from the default
/// source starts with no flags, and posting a modifier keycode does not
/// retro-fit them onto events that were already created, so a chord whose base
/// key carries no flags arrives as the bare key: `cmd+a` inserts a literal `a`.
/// Remote-input clients such as Screen Sharing re-derive modifiers from the
/// keycode transitions and ignore the flags, so both consumers are served.
pub fn press_key_bare_global(
    prompt: PromptInput,
    pid: i32,
    key: &str,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    crate::security_prompt::refuse_frontmost_keys(prompt)?;

    let key_code = target_key_code(pid, key, modifiers)?;
    let events = bare_chord_transitions(key_code, &modifier_keys(modifiers))
        .into_iter()
        .map(|(code, down, flags)| {
            let event = create_bare_keyboard_event(code, down)?;
            event.set_flags(flags);
            Ok(event)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    post_chord(&events)
}

fn post_chord(events: &[CGEvent]) -> anyhow::Result<()> {
    let dispatch = Dispatch::current();
    play_chord(
        events,
        || dispatch.admit(),
        |event| {
            post_hid_key(event);
            key_gap_sleep();
        },
    )
}

/// Both physical-text and bare chords are prebuilt in mirrored order.
/// On interruption send only the ups corresponding to downs already posted.
fn play_chord<T>(
    events: &[T],
    mut admit: impl FnMut() -> anyhow::Result<()>,
    mut post: impl FnMut(&T),
) -> anyhow::Result<()> {
    debug_assert_eq!(events.len() % 2, 0);
    let mut held = 0;
    let result = events[..events.len() / 2].iter().try_for_each(|event| {
        admit()?;
        post(event);
        held += 1;
        Ok(())
    });
    events[events.len() - held..].iter().for_each(post);
    result
}

/// The chord's transitions with the flags each one carries. A modifier's own
/// down is the first event that holds its flag and its up is the first that has
/// dropped it again, so the base key always sees the full chord.
fn bare_chord_transitions(
    key_code: u16,
    modifier_keys: &[(u16, CGEventFlags)],
) -> Vec<(u16, bool, CGEventFlags)> {
    let mut transitions = Vec::with_capacity(modifier_keys.len() * 2 + 2);
    let mut flags = CGEventFlags::CGEventFlagNull;
    let mut releases = Vec::with_capacity(modifier_keys.len());
    for &(code, flag) in modifier_keys {
        let previous = flags;
        flags |= flag;
        transitions.push((code, true, flags));
        releases.push((code, false, previous));
    }
    transitions.push((key_code, true, flags));
    transitions.push((key_code, false, flags));
    transitions.extend(releases.into_iter().rev());
    transitions
}

fn create_bare_keyboard_event(key_code: u16, key_down: bool) -> anyhow::Result<CGEvent> {
    unsafe {
        let event_ref = CGEventCreateKeyboardEvent(std::ptr::null_mut(), key_code, key_down);
        if event_ref.is_null() {
            anyhow::bail!("CGEventCreateKeyboardEvent with default source failed");
        }
        let event = CGEvent::from_ptr(event_ref);
        super::source::stamp_agent_event(&event);
        Ok(event)
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateKeyboardEvent(
        source: core_graphics::sys::CGEventSourceRef,
        key_code: u16,
        key_down: bool,
    ) -> core_graphics::sys::CGEventRef;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhysicalTextEvent {
    key_code: u16,
    key_down: bool,
    event_type: PhysicalEventType,
    shift: bool,
    text: Option<char>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhysicalEventType {
    KeyDown,
    KeyUp,
    FlagsChanged,
}

/// The key transitions of each press that types `text`.
fn plan_physical_keys(text: &str) -> anyhow::Result<Vec<Vec<PhysicalTextEvent>>> {
    plan_single_characters(text)
        .into_iter()
        .flat_map(|chunk| match chunk {
            TypingChunk::Text(run) => run.chars().collect(),
            TypingChunk::Control(ch) => vec![ch],
            TypingChunk::CrLf => vec!['\n'],
        })
        .map(physical_text_events)
        .collect()
}

fn physical_text_events(ch: char) -> anyhow::Result<Vec<PhysicalTextEvent>> {
    let (key_code, shift) = physical_key_for_char(ch).ok_or_else(|| {
        anyhow::anyhow!(
            "physical key text delivery does not support character U+{:04X}",
            ch as u32
        )
    })?;
    let mut events = Vec::with_capacity(if shift { 4 } else { 2 });
    if shift {
        events.push(PhysicalTextEvent {
            key_code: SHIFT_KEY_CODE,
            key_down: true,
            event_type: PhysicalEventType::FlagsChanged,
            shift: true,
            text: None,
        });
    }
    events.push(PhysicalTextEvent {
        key_code,
        key_down: true,
        event_type: PhysicalEventType::KeyDown,
        shift,
        text: Some(ch),
    });
    events.push(PhysicalTextEvent {
        key_code,
        key_down: false,
        event_type: PhysicalEventType::KeyUp,
        shift,
        text: Some(ch),
    });
    if shift {
        events.push(PhysicalTextEvent {
            key_code: SHIFT_KEY_CODE,
            key_down: false,
            event_type: PhysicalEventType::FlagsChanged,
            shift: false,
            text: None,
        });
    }
    Ok(events)
}

/// Map printable ASCII to the physical key that produces it on the standard US
/// layout. The Screen Sharing path intentionally sends only the returned
/// keycode and the required bare Shift transitions.
fn physical_key_for_char(ch: char) -> Option<(u16, bool)> {
    let lower = ch.to_ascii_lowercase();
    if ch.is_ascii_alphabetic() {
        return key_name_to_code(&lower.to_string())
            .ok()
            .map(|code| (code, ch.is_ascii_uppercase()));
    }
    if ch.is_ascii_digit() {
        return key_name_to_code(&ch.to_string())
            .ok()
            .map(|code| (code, false));
    }

    let (base, shift) = match ch {
        ' ' => ("space", false),
        '\t' => ("tab", false),
        '\n' | '\r' => ("return", false),
        '-' => ("-", false),
        '_' => ("-", true),
        '=' => ("=", false),
        '+' => ("=", true),
        '[' => ("[", false),
        '{' => ("[", true),
        ']' => ("]", false),
        '}' => ("]", true),
        '\\' => ("\\", false),
        '|' => ("\\", true),
        ';' => (";", false),
        ':' => (";", true),
        '\'' => ("'", false),
        '"' => ("'", true),
        ',' => (",", false),
        '<' => (",", true),
        '.' => (".", false),
        '>' => (".", true),
        '/' => ("/", false),
        '?' => ("/", true),
        '`' => ("`", false),
        '~' => ("`", true),
        '!' => ("1", true),
        '@' => ("2", true),
        '#' => ("3", true),
        '$' => ("4", true),
        '%' => ("5", true),
        '^' => ("6", true),
        '&' => ("7", true),
        '*' => ("8", true),
        '(' => ("9", true),
        ')' => ("0", true),
        _ => return None,
    };
    key_name_to_code(base).ok().map(|code| (code, shift))
}

/// Post a keyboard event to `pid` via SLEventPostToPid or fall back to
/// CGEvent::post_to_pid.
pub(super) fn post_keyboard_event(pid: i32, event: &CGEvent) {
    #[cfg(test)]
    if pid_sink::active() {
        return pid_sink::record(pid, event);
    }
    if !crate::input::skylight::post_to_pid(pid, event.as_ptr().cast()) {
        event.post_to_pid(pid);
    }
    crate::apps::invalidate_frontmost_pid_cache();
}

/// Test seam for [`post_keyboard_event`]: while a [`pid_sink::Capture`] is
/// live on this thread, PID-routed keyboard events are recorded instead of
/// invoking SkyLight or CoreGraphics posting.
#[cfg(test)]
mod pid_sink {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, EventField};
    use foreign_types::ForeignType;
    use std::cell::RefCell;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventKeyboardGetUnicodeString(
            event: core_graphics::sys::CGEventRef,
            max_string_length: libc::c_ulong,
            actual_string_length: *mut libc::c_ulong,
            unicode_string: *mut u16,
        );
    }

    pub(super) fn event_utf16(event: &CGEvent) -> Vec<u16> {
        let mut actual: libc::c_ulong = 0;
        // SAFETY: passing 0 and null queries the UTF-16 length without writing.
        unsafe {
            CGEventKeyboardGetUnicodeString(event.as_ptr(), 0, &mut actual, std::ptr::null_mut());
        }
        let len = actual as usize;
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len];
        let mut written: libc::c_ulong = 0;
        // SAFETY: `buf` holds `len` writable `u16` slots.
        unsafe {
            CGEventKeyboardGetUnicodeString(
                event.as_ptr(),
                len as libc::c_ulong,
                &mut written,
                buf.as_mut_ptr(),
            );
        }
        buf.truncate((written as usize).min(len));
        buf
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct RecordedKeyEvent {
        pub(super) pid: i32,
        pub(super) key_code: u16,
        pub(super) key_down: bool,
        pub(super) flags: CGEventFlags,
        pub(super) user_data: i64,
        pub(super) utf16: Vec<u16>,
    }

    impl RecordedKeyEvent {
        pub(super) fn text(&self) -> String {
            String::from_utf16(&self.utf16).expect("valid UTF-16 payload")
        }
    }

    thread_local! {
        static RECORDED: RefCell<Option<Vec<RecordedKeyEvent>>> = const { RefCell::new(None) };
    }

    pub(super) struct Capture;

    impl Capture {
        pub(super) fn start() -> Self {
            RECORDED.with(|recorded| *recorded.borrow_mut() = Some(Vec::new()));
            Self
        }

        pub(super) fn events(&self) -> Vec<RecordedKeyEvent> {
            RECORDED.with(|recorded| recorded.borrow().clone().unwrap_or_default())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            RECORDED.with(|recorded| *recorded.borrow_mut() = None);
        }
    }

    pub(super) fn active() -> bool {
        RECORDED.with(|recorded| recorded.borrow().is_some())
    }

    pub(super) fn record(pid: i32, event: &CGEvent) {
        RECORDED.with(|recorded| {
            if let Some(events) = recorded.borrow_mut().as_mut() {
                events.push(RecordedKeyEvent {
                    pid,
                    key_code: event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
                        as u16,
                    key_down: event.get_type() as u32 == CGEventType::KeyDown as u32,
                    flags: event.get_flags(),
                    user_data: event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                    utf16: event_utf16(event),
                });
            }
        });
    }
}

fn key_event_with_source(
    source: &CGEventSource,
    key_code: u16,
    key_down: bool,
    flags: CGEventFlags,
) -> anyhow::Result<CGEvent> {
    let event = CGEvent::new_keyboard_event(source.clone(), key_code, key_down)
        .map_err(|_| anyhow::anyhow!("CGEvent::new_keyboard_event failed"))?;
    // HIDSystemState can inherit physically held modifiers. Always overwrite
    // the event flags, including the empty case, so an unrelated Shift/Caps
    // state cannot leak into a targeted key press.
    event.set_flags(flags);
    Ok(event)
}

fn key_event(key_code: u16, key_down: bool, flags: CGEventFlags) -> anyhow::Result<CGEvent> {
    let source = agent_event_source()?;
    key_event_with_source(&source, key_code, key_down, flags)
}

pub(super) fn modifier_flags(modifiers: &[&str]) -> CGEventFlags {
    modifiers
        .iter()
        .filter_map(|modifier| modifier_key_code_and_flag(modifier))
        .fold(CGEventFlags::CGEventFlagNull, |flags, (_, flag)| {
            flags | flag
        })
}

/// Whether pressing `key` with `modifiers` on a focused, closed AppKit popup
/// button opens its menu: an arrow up or down, Space, Return or Enter with no
/// modifier. Letters and digits type-select an item instead.
pub fn opens_popup_menu(key: &str, modifiers: &[&str]) -> bool {
    if !modifiers.is_empty() {
        return false;
    }
    if key == " " {
        return true;
    }
    matches!(
        canonical_key_name(key).as_str(),
        "up" | "down" | "space" | "return" | "enter"
    )
}

/// A multi-character key name as `key_name_to_code` matches it: lower case
/// with spaces, `_` and `-` dropped, and common spellings folded onto one
/// name, so "Page_Down", "page-down", "PgDn" and "ArrowLeft" all work. Single
/// characters ("-", "_" never reaches here as a name) pass through unchanged.
pub(crate) fn canonical_key_name(key: &str) -> String {
    let lower = key.trim().to_lowercase();
    if lower.chars().count() < 2 {
        return lower;
    }
    let compact: String = lower
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .collect();
    match compact.as_str() {
        "pgdn" | "pgdown" => "pagedown",
        "pgup" => "pageup",
        "arrowleft" | "leftarrow" => "left",
        "arrowright" | "rightarrow" => "right",
        "arrowup" | "uparrow" => "up",
        "arrowdown" | "downarrow" => "down",
        "forwarddelete" | "fwddelete" | "deleteforward" => "forward_delete",
        "bksp" => "backspace",
        "escape" => "escape",
        "kpenter" | "numpadenter" => "enter",
        _ => return compact,
    }
    .to_owned()
}

pub(super) fn key_name_to_code(key: &str) -> anyhow::Result<u16> {
    let canonical = canonical_key_name(key);
    key_code_for_canonical(key, &canonical)
}

fn key_code_for_canonical(key: &str, canonical: &str) -> anyhow::Result<u16> {
    let code = match canonical {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" => 49,
        "delete" | "backspace" => 51,
        "escape" | "esc" => 53,
        "command" | "cmd" | "super" | "meta" | "win" => 55,
        "shift" => 56,
        "capslock" => 57,
        "option" | "alt" => 58,
        "control" | "ctrl" => 59,
        "fn" => 63,
        "home" => 115,
        "pageup" => 116,
        "del" | "forward_delete" => 117,
        "end" => 119,
        "pagedown" => 121,
        "left" | "left_arrow" => 123,
        "right" | "right_arrow" => 124,
        "down" | "down_arrow" => 125,
        "up" | "up_arrow" => 126,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "=" => 24,
        "9" => 25,
        "7" => 26,
        "-" => 27,
        "8" => 28,
        "0" => 29,
        "]" => 30,
        "o" => 31,
        "u" => 32,
        "[" => 33,
        "i" => 34,
        "p" => 35,
        "l" => 37,
        "j" => 38,
        "'" => 39,
        "k" => 40,
        ";" => 41,
        "\\" => 42,
        "," => 43,
        "/" => 44,
        "n" => 45,
        "m" => 46,
        "." => 47,
        "`" => 50,
        _ => anyhow::bail!("{}", unknown_key_message(key)),
    };
    Ok(code)
}

/// The characters a keyboard layout types, by virtual key code: with no
/// modifier, with Command held and with Control held. The Command layer is
/// QWERTY on Russian and on Dvorak - QWERTY ⌘ and the same as the plain one
/// on AZERTY and QWERTZ; the Control layer types control characters (`^C` for
/// the key that types `c`) on most layouts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyLayout {
    plain: Vec<(u16, char)>,
    command: Vec<(u16, char)>,
    control: Vec<(u16, char)>,
}

impl KeyLayout {
    /// Return and Tab type `^M` and `^I` with Control held: they are left out
    /// of the Control layer so `ctrl+m` presses the M key.
    fn new(plain: Vec<(u16, char)>, command: Vec<(u16, char)>, control: Vec<(u16, char)>) -> Self {
        let named: Vec<u16> = plain
            .iter()
            .filter(|(_, typed)| typed.is_control())
            .map(|&(code, _)| code)
            .collect();
        let control = control
            .into_iter()
            .filter(|(code, _)| !named.contains(code))
            .collect();
        Self {
            plain,
            command,
            control,
        }
    }
}

/// The single non-whitespace, non-control character a canonicalized key name
/// represents, or `None` for named, empty, whitespace, and control keys.
///
/// Only `Some(_)` keys consult the active keyboard layout; every other key
/// resolves straight to its fixed US virtual key code without querying
/// `NSRunningApplication` or Text Input Sources.
fn layout_character(canonical_name: &str) -> Option<char> {
    let mut chars = canonical_name.chars();
    let (Some(character), None) = (chars.next(), chars.next()) else {
        return None;
    };
    (!character.is_whitespace() && !character.is_control()).then_some(character)
}

#[cfg(test)]
fn chord_key_code(
    key: &str,
    modifiers: &[&str],
    layout: Option<&KeyLayout>,
) -> anyhow::Result<u16> {
    let canonical = canonical_key_name(key);
    let us = key_code_for_canonical(key, &canonical);
    let (Some(character), Some(layout)) = (layout_character(&canonical), layout) else {
        return us;
    };
    chord_key_code_for_char(us, character, modifiers, layout)
}

/// The virtual key a chord presses for a single printable `character` with
/// `modifiers` held on `layout`, keeping `us` when the layer has no key for it
/// or already maps `us` to `character`.
///
/// A single printable character is pressed by the key that types it with
/// those modifiers, so the app receives what the user's own keyboard sends
/// for that shortcut: `cmd+a` presses the AZERTY A key (US Q), `ctrl+c` on
/// Russian the key whose Control layer types `^C`. Command reads the Command
/// layer, Control the Control layer, any other chord the plain one. When
/// several keys type the character, the US key is kept, then the one that
/// types it with no modifier (Turkish F types `^C` on its C and Ç keys). A character the layer has no
/// key for, a named key, and every key when the layout could not be read keep
/// the US position, as macOS does for a shortcut whose character is not on
/// the layout.
fn chord_key_code_for_char(
    us: anyhow::Result<u16>,
    character: char,
    modifiers: &[&str],
    layout: &KeyLayout,
) -> anyhow::Result<u16> {
    let held = |code: u16| {
        modifiers.iter().any(|modifier| {
            modifier_key_code_and_flag(modifier).is_some_and(|(key, _)| key == code)
        })
    };
    let character = character.to_lowercase().next().unwrap_or(character);
    let (keys, control) = if held(55) {
        (&layout.command, None)
    } else if held(59) {
        let control = character
            .is_ascii_lowercase()
            .then(|| char::from(character as u8 & 0x1f));
        (&layout.control, control)
    } else {
        (&layout.plain, None)
    };
    let codes: Vec<u16> = keys
        .iter()
        .filter(|&&(_, typed)| {
            typed.to_lowercase().eq(std::iter::once(character)) || Some(typed) == control
        })
        .map(|&(code, _)| code)
        .collect();
    let keycap = codes.iter().copied().find(|code| {
        layout.plain.iter().any(|&(key, typed)| {
            key == *code && typed.to_lowercase().eq(std::iter::once(character))
        })
    });
    match us {
        Ok(code) if codes.contains(&code) => Ok(code),
        _ => keycap.or(codes.first().copied()).map_or(us, Ok),
    }
}

/// The virtual key a chord aimed at `pid` presses, on the current keyboard
/// layout. Every chord path resolves its key here. Screen Sharing forwards key
/// positions to a guest whose layout this host cannot read, so it keeps the US
/// positions its text path (`physical_key_for_char`) assumes too: the host
/// layout would press AZERTY's A key (US Q) for `cmd+a` on a US guest.
fn target_key_code(
    pid: impl Into<Option<i32>>,
    key: &str,
    modifiers: &[&str],
) -> anyhow::Result<u16> {
    target_key_code_with(
        pid.into(),
        key,
        modifiers,
        is_screen_sharing_pid,
        target_layout,
    )
}

fn target_key_code_with(
    pid: Option<i32>,
    key: &str,
    modifiers: &[&str],
    is_screen_sharing: impl FnOnce(i32) -> bool,
    resolve_layout: impl FnOnce(bool) -> Option<Arc<KeyLayout>>,
) -> anyhow::Result<u16> {
    let canonical = canonical_key_name(key);
    let us = key_code_for_canonical(key, &canonical);
    let Some(character) = layout_character(&canonical) else {
        return us;
    };
    let screen_sharing = pid.is_some_and(is_screen_sharing);
    match resolve_layout(screen_sharing).as_deref() {
        Some(layout) => chord_key_code_for_char(us, character, modifiers, layout),
        None => us,
    }
}

/// The virtual key `key` with `modifiers` presses on the current keyboard
/// layout, as `press_key` resolves it for a local app.
pub fn layout_key_code(key: &str, modifiers: &[&str]) -> anyhow::Result<u16> {
    target_key_code(None, key, modifiers)
}

fn target_layout(screen_sharing: bool) -> Option<Arc<KeyLayout>> {
    (!screen_sharing).then(current_layout).flatten()
}

/// The main typing keys (the ANSI/ISO block). The keypad is left out: its
/// keys send navigation keys with Num Lock off and are not where a shortcut's
/// character is.
const TYPING_KEY_CODES: std::ops::RangeInclusive<u16> = 0..=50;

/// The current keyboard layout, or `None` when it has no Unicode layout data
/// or could not be read with the thread affinity Text Input Sources requires
/// (see [`super::input_source`]); chords then keep their US key positions.
///
/// In a process with a main run loop the layout is read once on the main
/// queue and cached until the selected or enabled input sources change.
fn current_layout() -> Option<Arc<KeyLayout>> {
    static CACHE: Mutex<Option<(u64, Option<Arc<KeyLayout>>)>> = Mutex::new(None);

    if let Some(generation) = input_source::generation() {
        if let Some((cached, layout)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *cached == generation {
                return layout.clone();
            }
        }
    }
    input_source::run(move || {
        let generation = input_source::generation();
        let layout = read_current_layout().map(Arc::new);
        if let Some(generation) = generation {
            *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, layout.clone()));
        }
        layout
    })
    .flatten()
}

/// Read the current layout with `UCKeyTranslate`. Text Input Sources calls:
/// only through [`input_source::run`].
fn read_current_layout() -> Option<KeyLayout> {
    use core_foundation::base::{CFRelease, CFTypeRef};
    use core_foundation::data::{CFDataGetBytePtr, CFDataRef};
    use core_foundation::string::CFStringRef;

    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
        fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
        fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
        fn LMGetKbdType() -> u8;
        fn UCKeyTranslate(
            layout: *const u8,
            key_code: u16,
            key_action: u16,
            modifier_key_state: u32,
            keyboard_type: u32,
            options: u32,
            dead_key_state: *mut u32,
            max_length: usize,
            actual_length: *mut usize,
            unicode: *mut u16,
        ) -> i32;
    }
    const KEY_ACTION_DISPLAY: u16 = 3;
    const NO_DEAD_KEYS: u32 = 1;
    // `cmdKey >> 8` and `controlKey >> 8`, the modifier states UCKeyTranslate takes.
    const COMMAND_STATE: u32 = 0x01;
    const CONTROL_STATE: u32 = 0x10;

    unsafe {
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            return None;
        }
        let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let layout = (!data.is_null()).then(|| {
            let bytes = CFDataGetBytePtr(data as CFDataRef);
            let keyboard_type = u32::from(LMGetKbdType());
            let layer = |state: u32| {
                TYPING_KEY_CODES
                    .filter_map(|code| {
                        let mut dead = 0u32;
                        let mut length = 0usize;
                        let mut unicode = [0u16; 4];
                        let status = UCKeyTranslate(
                            bytes,
                            code,
                            KEY_ACTION_DISPLAY,
                            state,
                            keyboard_type,
                            NO_DEAD_KEYS,
                            &mut dead,
                            unicode.len(),
                            &mut length,
                            unicode.as_mut_ptr(),
                        );
                        let mut typed =
                            char::decode_utf16(unicode[..length.min(4)].iter().copied());
                        match (status, typed.next(), typed.next()) {
                            (0, Some(Ok(character)), None) => Some((code, character)),
                            _ => None,
                        }
                    })
                    .collect()
            };
            KeyLayout::new(layer(0), layer(COMMAND_STATE), layer(CONTROL_STATE))
        });
        CFRelease(source);
        layout
    }
}

/// The error for a name `key_name_to_code` does not know, saying what to send
/// instead: a combination such as "shift+Right" is a key plus modifiers, and
/// a printable symbol is text.
fn unknown_key_message(key: &str) -> String {
    if key.chars().count() > 1 && key.contains('+') && !key.ends_with('+') {
        let parts: Vec<&str> = key.split('+').collect();
        let (modifiers, name) = parts.split_at(parts.len() - 1);
        return format!(
            "Unknown key name: {key}. A key name is one key, not a combination. Send the last \
             part as the key and the rest as modifiers, e.g. key:\"{}\" with modifiers:{:?}, \
             or use the hotkey tool with keys:{:?}.",
            name[0],
            modifiers
                .iter()
                .map(|m| m.to_lowercase())
                .collect::<Vec<_>>(),
            parts
        );
    }
    format!(
        "Unknown key name: {key}. Use a key name such as return, tab, escape, space, delete, \
         left, right, up, down, pageup, pagedown, home, end, f1..f12, or a single letter or \
         digit; to enter other characters (for example * or $) use type_text."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::{
        event::{CGEventType, EventField},
        event_source::CGEventSourceStateID,
    };

    #[test]
    fn interrupted_chords_release_only_the_modifiers_that_went_down() {
        for allowed in 0..=3 {
            let mut attempts = 0;
            let mut sent = Vec::new();
            let result = play_chord(
                &[1, 2, 3, -3, -2, -1],
                || {
                    attempts += 1;
                    anyhow::ensure!(attempts <= allowed, "focus lost");
                    Ok(())
                },
                |key| sent.push(*key),
            );
            assert_eq!(result.is_ok(), allowed == 3);
            assert_eq!(
                sent,
                (1..=allowed)
                    .chain((1..=allowed).rev().map(|i| -i))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn arrows_space_and_return_open_a_popup_menu_letters_do_not() {
        for key in [
            "down",
            "Up",
            "space",
            " ",
            "return",
            "enter",
            "kp_enter",
            "ArrowDown",
        ] {
            assert!(opens_popup_menu(key, &[]), "{key}");
        }
        for key in ["o", "O", "7", "tab", "escape", "left", "right"] {
            assert!(!opens_popup_menu(key, &[]), "{key}");
        }
        assert!(!opens_popup_menu("down", &["shift"]));
    }

    /// Every global-HID key primitive checks for a security prompt before
    /// its first event. Removing one of those checks fails here. Keys are
    /// named by keycode-free names ("return") so the layout is not consulted.
    #[test]
    fn hid_key_primitives_send_nothing_to_a_security_prompt() {
        use crate::security_prompt::fixture::PromptShown;
        use cua_driver_core::os::{Refusal, RefusalCode};
        type Primitive = fn(PromptInput) -> anyhow::Result<()>;
        let primitives: [(&str, Primitive); 4] = [
            ("press_key_global", |prompt| {
                press_key_global(prompt, "return", &["shift"])
            }),
            ("press_key_bare_global", |prompt| {
                press_key_bare_global(prompt, -1, "return", &["cmd"])
            }),
            ("type_text_global", |prompt| {
                type_text_global(prompt, "ab", 0)
            }),
            ("type_text_physical_global", |prompt| {
                type_text_physical_global(prompt, "ab", 0)
            }),
        ];
        let _prompt = PromptShown::start();
        for (name, primitive) in primitives {
            let capture = hid_sink::Capture::start();
            let error = primitive(PromptInput::Refuse).expect_err(name);
            let refusal = Refusal::from(error);
            assert!(
                refusal.is(RefusalCode::SecurityPromptProtected),
                "{name}: {refusal}"
            );
            assert_eq!(capture.posted(), 0, "{name} typed into the prompt");
            drop(capture);

            // Unrestricted mode lifts the refusal: the same keys go out.
            let capture = hid_sink::Capture::start();
            primitive(PromptInput::Allow).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(capture.posted() > 0, "{name} sent nothing when allowed");
        }
    }

    #[test]
    fn common_key_spellings_resolve_to_one_key() {
        for (spelling, name) in [
            ("Page_Down", "pagedown"),
            ("page-down", "pagedown"),
            ("PgDn", "pagedown"),
            ("Page Up", "pageup"),
            ("ArrowLeft", "left"),
            ("left_arrow", "left"),
            ("Forward_Delete", "del"),
            ("ESC", "escape"),
            ("KP_Enter", "return"),
        ] {
            assert_eq!(
                super::key_name_to_code(spelling).unwrap(),
                super::key_name_to_code(name).unwrap(),
                "{spelling}"
            );
        }
        // Single characters are keys in their own right.
        assert_eq!(super::key_name_to_code("-").unwrap(), 27);
        assert!(super::key_name_to_code("asterisk").is_err());
    }

    #[test]
    fn unknown_key_errors_say_what_to_send_instead() {
        let combo = key_name_to_code("shift+Right").unwrap_err().to_string();
        assert!(combo.contains("modifiers"), "{combo}");
        assert!(combo.contains("hotkey"), "{combo}");
        assert!(combo.contains("key:\"Right\""), "{combo}");
        let symbol = key_name_to_code("asterisk").unwrap_err().to_string();
        assert!(symbol.contains("type_text"), "{symbol}");
        assert!(key_name_to_code("shift").is_ok());
    }

    /// cua-spacesd names the Meta key `super` (the cross-platform name), and
    /// the macOS driver dropped it: `cua do hotkey cmd+w` pressed a bare `w`.
    #[test]
    fn super_meta_and_win_are_command() {
        for name in ["cmd", "command", "super", "meta", "win", "Super"] {
            assert_eq!(
                modifier_key_code_and_flag(name),
                Some((55, CGEventFlags::CGEventFlagCommand)),
                "{name}"
            );
            assert_eq!(
                modifier_flags(&[name]),
                CGEventFlags::CGEventFlagCommand,
                "{name}"
            );
            assert_eq!(key_name_to_code(name).unwrap(), 55, "{name}");
        }
    }

    #[test]
    fn physical_text_uses_flags_changed_for_balanced_shift_transitions() {
        assert_eq!(
            physical_text_events('a').unwrap(),
            vec![
                PhysicalTextEvent {
                    key_code: 0,
                    key_down: true,
                    event_type: PhysicalEventType::KeyDown,
                    shift: false,
                    text: Some('a'),
                },
                PhysicalTextEvent {
                    key_code: 0,
                    key_down: false,
                    event_type: PhysicalEventType::KeyUp,
                    shift: false,
                    text: Some('a'),
                },
            ]
        );
        assert_eq!(
            physical_text_events('Z').unwrap(),
            vec![
                PhysicalTextEvent {
                    key_code: 56,
                    key_down: true,
                    event_type: PhysicalEventType::FlagsChanged,
                    shift: true,
                    text: None,
                },
                PhysicalTextEvent {
                    key_code: 6,
                    key_down: true,
                    event_type: PhysicalEventType::KeyDown,
                    shift: true,
                    text: Some('Z'),
                },
                PhysicalTextEvent {
                    key_code: 6,
                    key_down: false,
                    event_type: PhysicalEventType::KeyUp,
                    shift: true,
                    text: Some('Z'),
                },
                PhysicalTextEvent {
                    key_code: 56,
                    key_down: false,
                    event_type: PhysicalEventType::FlagsChanged,
                    shift: false,
                    text: None,
                },
            ]
        );
        assert_eq!(physical_key_for_char('1'), Some((18, false)));
        assert_eq!(physical_key_for_char('!'), Some((18, true)));
        assert_eq!(physical_key_for_char('/'), Some((44, false)));
        assert_eq!(physical_key_for_char('?'), Some((44, true)));
    }

    #[test]
    fn bare_modifier_events_derive_type_and_flags_from_default_source() {
        let shift_down = create_bare_keyboard_event(SHIFT_KEY_CODE, true).unwrap();
        assert_eq!(
            shift_down.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            crate::input::source::AGENT_EVENT_SOURCE_USER_DATA
        );
        assert_eq!(
            shift_down.get_type() as u32,
            CGEventType::FlagsChanged as u32
        );
        assert!(
            shift_down
                .get_flags()
                .contains(CGEventFlags::CGEventFlagShift),
            "bare Shift down must derive the active Shift flag"
        );
        assert_eq!(
            shift_down
                .get_integer_value_field(core_graphics::event::EventField::EVENT_SOURCE_STATE_ID),
            CGEventSourceStateID::CombinedSessionState as i64,
            "NULL source must resolve to the default combined-session state, not HID state"
        );

        let shift_up = create_bare_keyboard_event(SHIFT_KEY_CODE, false).unwrap();
        assert_eq!(shift_up.get_type() as u32, CGEventType::FlagsChanged as u32);
        assert!(
            !shift_up
                .get_flags()
                .contains(CGEventFlags::CGEventFlagShift),
            "bare Shift up must derive cleared Shift state"
        );

        let z_down = create_bare_keyboard_event(6, true).unwrap();
        assert_eq!(z_down.get_type() as u32, CGEventType::KeyDown as u32);
        assert_eq!(
            z_down
                .get_integer_value_field(core_graphics::event::EventField::KEYBOARD_EVENT_KEYCODE),
            6
        );
    }

    #[test]
    fn pid_key_press_releases_the_base_key_without_command() {
        let chord = modifier_flags(&["cmd", "shift"]);
        assert_eq!(
            pid_key_press(33, chord),
            [
                (33, true, chord),
                (33, false, CGEventFlags::CGEventFlagShift),
            ]
        );
        let all = modifier_flags(&["cmd", "shift", "ctrl", "option"]);
        assert_eq!(
            pid_key_press(0, all)[1],
            (0, false, modifier_flags(&["shift", "ctrl", "option"]))
        );
        // Chords without Command keep their flags on both halves.
        let no_command = modifier_flags(&["ctrl", "shift"]);
        assert_eq!(
            pid_key_press(0, no_command),
            [(0, true, no_command), (0, false, no_command)]
        );
    }

    /// The foreground rung. A Mac Catalyst app repeats a key command while
    /// UIKit believes its chord is held, so the base key goes up and then
    /// every modifier in reverse order, and the last transition carries no
    /// flags (#7758).
    #[test]
    fn bare_command_chord_orders_modifier_base_and_reverse_release() {
        let command = (55, CGEventFlags::CGEventFlagCommand);
        assert_eq!(
            bare_chord_transitions(9, &[command]),
            vec![
                (55, true, CGEventFlags::CGEventFlagCommand),
                (9, true, CGEventFlags::CGEventFlagCommand),
                (9, false, CGEventFlags::CGEventFlagCommand),
                (55, false, CGEventFlags::CGEventFlagNull),
            ]
        );
        let shift = (56, CGEventFlags::CGEventFlagShift);
        let chord = modifier_flags(&["cmd", "shift"]);
        assert_eq!(
            bare_chord_transitions(33, &[command, shift]),
            vec![
                (55, true, CGEventFlags::CGEventFlagCommand),
                (56, true, chord),
                (33, true, chord),
                (33, false, chord),
                (56, false, CGEventFlags::CGEventFlagCommand),
                (55, false, CGEventFlags::CGEventFlagNull),
            ]
        );
    }

    /// The default source derives a modifier's own flag from its keycode but
    /// has nothing to derive from for the base key, which is what turned
    /// `cmd+a` into a literal `a` on the foreground rung.
    #[test]
    fn bare_base_key_carries_the_chord_flags_the_default_source_cannot_derive() {
        let command_down = create_bare_keyboard_event(55, true).unwrap();
        assert_eq!(
            command_down.get_type() as u32,
            CGEventType::FlagsChanged as u32
        );
        assert!(
            command_down
                .get_flags()
                .contains(CGEventFlags::CGEventFlagCommand),
            "bare Command down must derive the active Command flag"
        );

        let bare_base = create_bare_keyboard_event(0, true).unwrap();
        assert!(
            !bare_base
                .get_flags()
                .contains(CGEventFlags::CGEventFlagCommand),
            "the default source cannot derive Command for a non-modifier keycode"
        );

        let (code, down, flags) =
            bare_chord_transitions(0, &[(55, CGEventFlags::CGEventFlagCommand)])[1];
        let carried = create_bare_keyboard_event(code, down).unwrap();
        carried.set_flags(flags);
        assert!(
            carried
                .get_flags()
                .contains(CGEventFlags::CGEventFlagCommand),
            "the chord's base key must carry Command"
        );
    }

    #[test]
    fn physical_text_rejects_characters_without_a_lossless_keycode() {
        let error = physical_text_events('🙂').unwrap_err().to_string();
        assert!(error.contains("U+1F642"), "{error}");
    }

    #[test]
    fn physical_text_covers_printable_ascii_and_common_text_whitespace() {
        for byte in 0x20_u8..=0x7e {
            let ch = char::from(byte);
            assert!(
                physical_key_for_char(ch).is_some(),
                "missing physical key for ASCII {ch:?}"
            );
        }
        for ch in ['\t', '\n', '\r'] {
            assert!(
                physical_key_for_char(ch).is_some(),
                "missing physical key for whitespace {ch:?}"
            );
        }
    }

    #[test]
    fn typed_newlines_and_tabs_are_real_return_and_tab_keys() {
        let return_code = key_name_to_code("return").unwrap();
        assert_eq!(control_key_for_char('\n'), Some(return_code));
        assert_eq!(control_key_for_char('\r'), Some(return_code));
        assert_eq!(
            control_key_for_char('\t'),
            Some(key_name_to_code("tab").unwrap())
        );
        for ch in ['a', ' ', '/', ':', 'é'] {
            assert_eq!(control_key_for_char(ch), None, "{ch:?}");
        }
    }

    /// A layout from the characters its keys 0..=50 type with no modifier,
    /// Command and Control, as `UCKeyTranslate` reads them on macOS 26
    /// (dumped from the installed layouts; `\0` is a key that types nothing).
    fn layout([plain, command, control]: [&str; 3]) -> KeyLayout {
        let keys = |row: &str| -> Vec<(u16, char)> {
            assert_eq!(row.chars().count(), 51);
            (0u16..)
                .zip(row.chars())
                .filter(|&(_, typed)| typed != '\0')
                .collect()
        };
        KeyLayout::new(keys(plain), keys(command), keys(control))
    }

    /// ABC: plain, Command and Control layers.
    const US: [&str; 3] = [
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
        "\x01\x13\x04\x06\x08\x07\x1a\x18\x03\x160\x02\x11\x17\x05\x12\x19\x14123465=97\x1f80\x1d\x0f\x15\x1b\t\x10\r\x0c\n'\x0b;\x1c,/\x0e\r.\t `",
    ];
    /// French: plain, Command and Control layers.
    const FRENCH: [&str; 3] = [
        "qsdfhgwxcv@bazeryt&é\"'§(-çè)!à$ou^ip\rljùkm`;=n,:\t <",
        "qsdfhgwxcv@bazeryt&é\"'§(-çè)!à$ou^ip\rljùkm`;=n,:\t <",
        "\x11\x13\x04\x06\x08\x07\x17\x18\x03\x160\x02\x01\x1a\x05\x12\x19\x141234\x1d5\x1f\x1c7\x1b8\0\x1d\x0f\x15\x1e\t\x10\r\x0c\nù\x0b\r\x1c;=\x0e,:\t <",
    ];
    /// German: plain, Command and Control layers.
    const GERMAN: [&str; 3] = [
        "asdfhgyxcv^bqwerzt123465´97ß80+ouüip\rljäkö#,-nm.\t <",
        "asdfhgyxcv^bqwerzt123465´97ß80+ouüip\rljäkö#,-nm.\t <",
        "\x01\x13\x04\x06\x08\x07\x19\x18\x03\x16\x1e\x02\x11\x17\x05\x12\x1a\x14123465´97ß80+\x0f\x15\x1d\t\x10\r\x0c\n\x1b\x0b\x1c#,-\x0e\r.\t <",
    ];
    /// Russian: plain, Command and Control layers.
    const RUSSIAN: [&str; 3] = [
        "фыварпячсм>ийцукне123465=97-80ъщгхшз\rдоэлжёб/тью\t ]",
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
        "\x01\x13\x04\x06\x08\x07\x1a\x18\x03\x160\x02\x11\x17\x05\x12\x19\x14123465=97\x1f80\x1d\x0f\x15\x1b\t\x10\r\x0c\n'\x0b;\x1c,/\x0e\r.\t `",
    ];
    /// Dvorak – QWERTY ⌘: plain, Command and Control layers.
    const DVORAK_QWERTY_CMD: [&str; 3] = [
        "aoeudi;qjk§x',.pfy123465]97[80=rg/cl\rnh-ts\\wzbmv\t `",
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
        "\x01\x13\x04\x06\x08\x07\x1a\x18\x03\x160\x02\x11\x17\x05\x12\x19\x14123465=97\x1f80\x1d\x0f\x15\x1b\t\x10\r\x0c\n'\x0b;\x1c,/\x0e\r.\t `",
    ];
    /// Hungarian: plain, Command and Control layers.
    const HUNGARIAN: [&str; 3] = [
        "asdfhgyxcv0bqwerzt123465ó97ü8öúouőip\rljákéű,-nm.\t í",
        "asdfhgyxcv0bqwerzt123465ó97ü8öúouőip\rljákéű,-nm.\t í",
        "\x01\x13\x04\x06\x08\x07\x19\x18\x03\x160\x02\x11\x17\x05\x12\x1a\x14123465=97\x1f80\x1d\x0f\x15\x1b\t\x10\r\x0c\n'\x0b;\x1c,/\x0e\r.\t `",
    ];
    /// Lithuanian – QWERTY: plain, Command and Control layers.
    const LITHUANIAN: [&str; 3] = [
        "asdfhgzxcv§bqwerytąčęėšįž„ų-ū“]ou[ip\rlj'k;\\,/nm.\t `",
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
        "asdfhgzxcv§bqweryt123465=97-80]ou[ip\rlj'k;\\,/nm.\t `",
    ];

    fn code(key: &str, modifiers: &[&str], layout: [&str; 3]) -> u16 {
        chord_key_code(key, modifiers, Some(&self::layout(layout))).unwrap()
    }

    /// HW-106: `cmd+a` on an AZERTY Mac pressed the US A key, which types
    /// `q` there, and Slack quit.
    #[test]
    fn azerty_shortcuts_press_the_key_that_types_their_letter() {
        assert_eq!(code("a", &["cmd"], FRENCH), 12);
        assert_eq!(code("q", &["cmd"], FRENCH), 0);
        assert_eq!(code("w", &["cmd"], FRENCH), 6);
        assert_eq!(code("z", &["cmd", "shift"], FRENCH), 13);
        assert_eq!(code("A", &["cmd"], FRENCH), 12);
        assert_eq!(code("a", &["ctrl"], FRENCH), 12);
        // Return types ^M with Control held too; the M key is pressed.
        assert_eq!(code("m", &["ctrl"], FRENCH), 41);
        // Letters that sit where US has them keep the US key.
        assert_eq!(code("c", &["cmd"], FRENCH), 8);
        // Symbols too: cmd+= zooms in rather than pressing AZERTY `-`.
        assert_eq!(code("=", &["cmd"], FRENCH), 44);
        assert_eq!(code("-", &["cmd"], FRENCH), 24);
    }

    #[test]
    fn qwertz_swaps_y_and_z() {
        assert_eq!(code("z", &["cmd"], GERMAN), 16);
        assert_eq!(code("y", &["ctrl"], GERMAN), 6);
        assert_eq!(code("ß", &[], GERMAN), 27);
    }

    /// Russian and Dvorak - QWERTY ⌘ type QWERTY with Command or Control
    /// held, so their shortcuts are on the QWERTY keys.
    #[test]
    fn chords_read_the_layer_of_their_modifiers() {
        assert_eq!(code("c", &["cmd"], RUSSIAN), 8);
        assert_eq!(code("c", &["ctrl"], RUSSIAN), 8);
        assert_eq!(code("c", &["cmd"], DVORAK_QWERTY_CMD), 8);
        assert_eq!(code("c", &["ctrl"], DVORAK_QWERTY_CMD), 8);
        assert_eq!(code("c", &["shift"], DVORAK_QWERTY_CMD), 34);
        // Lithuanian types plain letters with Control held.
        assert_eq!(code("c", &["ctrl"], LITHUANIAN), 8);
    }

    /// Turkish F types `^C` on its C key (9) and its Ç key (11).
    #[test]
    fn of_several_keys_the_one_that_types_the_letter_is_pressed() {
        // The Ç key first, as if it came first in the layout.
        let turkish_f = KeyLayout::new(
            vec![(8, 'ü'), (9, 'c'), (11, 'ç')],
            vec![(8, 'ü'), (9, 'c'), (11, 'ç')],
            vec![(11, '\x03'), (8, '\x16'), (9, '\x03')],
        );
        assert_eq!(chord_key_code("c", &["ctrl"], Some(&turkish_f)).unwrap(), 9);
    }

    /// Digits are where the layer types them: Hungarian has 0 left of 1.
    /// AZERTY types `&` on the 1 key with Command held, so the 1 key stays.
    #[test]
    fn digits_are_pressed_where_the_layer_types_them() {
        assert_eq!(code("0", &["cmd"], HUNGARIAN), 10);
        assert_eq!(code("1", &["cmd"], FRENCH), 18);
        assert_eq!(code("1", &["ctrl"], FRENCH), 18);
        assert_eq!(code("1", &["cmd"], LITHUANIAN), 18);
        assert_eq!(code("5", &["cmd"], US), 23);
    }

    /// Like macOS for a shortcut whose character is not on the layout.
    #[test]
    fn a_character_the_layer_lacks_keeps_its_us_key() {
        assert_eq!(code("[", &["cmd"], FRENCH), 33);
        assert_eq!(code("c", &[], RUSSIAN), 8);
    }

    #[test]
    fn named_keys_keep_their_positions() {
        for (key, us) in [
            ("return", 36),
            ("left", 123),
            ("f5", 96),
            ("space", 49),
            ("tab", 48),
        ] {
            assert_eq!(code(key, &["ctrl"], FRENCH), us, "{key}");
        }
        assert_eq!(chord_key_code("a", &["cmd"], None).unwrap(), 0);
        assert!(chord_key_code("asterisk", &[], Some(&layout(FRENCH)))
            .unwrap_err()
            .to_string()
            .contains("Unknown key name"));
    }

    /// A French host driving a US guest through Screen Sharing: `cmd+a` must
    /// press the US A key, not the host's AZERTY A key (US Q).
    #[test]
    fn screen_sharing_chords_keep_us_positions() {
        assert!(target_layout(true).is_none());
        assert_eq!(
            chord_key_code("a", &["cmd"], target_layout(true).as_deref()).unwrap(),
            0
        );
    }

    #[test]
    fn named_and_non_printable_keys_skip_screen_sharing_and_layout_lookups() {
        for (key, expected) in [
            ("space", 49),
            ("Space", 49),
            ("return", 36),
            ("enter", 36),
            ("tab", 48),
            ("escape", 53),
            ("esc", 53),
            ("up", 126),
            ("ArrowUp", 126),
            ("down", 125),
            ("left", 123),
            ("right", 124),
            ("backspace", 51),
            ("delete", 51),
            ("page_down", 121),
            ("f1", 122),
            ("f5", 96),
            ("f12", 111),
        ] {
            let actual = target_key_code_with(
                Some(42),
                key,
                &[],
                |_| panic!("is_screen_sharing_pid must not run for {key:?}"),
                |_| panic!("target_layout must not run for {key:?}"),
            );
            assert_eq!(actual.unwrap(), expected, "{key:?}");
        }

        for key in [
            "", " ", "\t", "\n", "\r", "\u{00a0}", "\x01", "\x1b", "\x7f", "asterisk",
        ] {
            let actual = target_key_code_with(
                Some(42),
                key,
                &[],
                |_| panic!("is_screen_sharing_pid must not run for {key:?}"),
                |_| panic!("target_layout must not run for {key:?}"),
            );
            assert!(actual.is_err(), "{key:?} should return Unknown key name");
        }
    }

    #[test]
    fn printable_single_characters_still_resolve_layout() {
        let french = Arc::new(layout(FRENCH));
        for (key, modifiers, expected) in [
            ("a", &["cmd"][..], 12),
            ("A", &["cmd"][..], 12),
            (" a ", &["cmd"][..], 12),
            ("=", &["cmd"][..], 44),
            ("-", &["cmd"][..], 24),
            ("0", &[][..], 29),
        ] {
            let ss_calls = std::cell::Cell::new(0usize);
            let layout_arg = std::cell::Cell::new(None);
            let actual = target_key_code_with(
                Some(42),
                key,
                modifiers,
                |pid| {
                    assert_eq!(pid, 42);
                    ss_calls.set(ss_calls.get() + 1);
                    false
                },
                |screen_sharing| {
                    layout_arg.set(Some(screen_sharing));
                    (!screen_sharing).then(|| Arc::clone(&french))
                },
            )
            .unwrap();
            assert_eq!(actual, expected, "{key:?}");
            assert_eq!(ss_calls.get(), 1, "{key:?}");
            assert_eq!(layout_arg.get(), Some(false), "{key:?}");
        }

        let german = Arc::new(layout(GERMAN));
        assert_eq!(
            target_key_code_with(Some(42), "ß", &[], |_| false, |_| Some(german)).unwrap(),
            27
        );

        let hungarian = Arc::new(layout(HUNGARIAN));
        assert_eq!(
            target_key_code_with(Some(42), "0", &["cmd"], |_| false, |_| Some(hungarian)).unwrap(),
            10
        );

        // Screen Sharing keeps the US position for printable chords.
        let layout_arg = std::cell::Cell::new(None);
        let us = target_key_code_with(
            Some(99),
            "a",
            &["cmd"],
            |pid| pid == 99,
            |screen_sharing| {
                layout_arg.set(Some(screen_sharing));
                (!screen_sharing).then(|| Arc::clone(&french))
            },
        )
        .unwrap();
        assert_eq!(us, 0);
        assert_eq!(layout_arg.get(), Some(true));

        // Without a pid, screen-sharing is skipped while layout still resolves.
        let local = target_key_code_with(
            None,
            "a",
            &["cmd"],
            |_| panic!("is_screen_sharing_pid must not run without a pid"),
            |screen_sharing| {
                assert!(!screen_sharing);
                Some(Arc::clone(&french))
            },
        )
        .unwrap();
        assert_eq!(local, 12);
    }

    /// Reads the host's real layout through Carbon: per-user state, so not in
    /// plain `cargo test`.
    #[test]
    #[ignore = "reads the host keyboard layout"]
    fn the_current_layout_types_its_letters() {
        let layout = current_layout().expect("current layout has Unicode data");
        for letter in 'a'..='z' {
            if layout.plain.iter().all(|&(_, typed)| typed != letter) {
                continue;
            }
            let code = chord_key_code(&letter.to_string(), &[], Some(&*layout)).unwrap();
            assert!(layout.plain.contains(&(code, letter)), "{letter}");
        }
    }
}

#[cfg(test)]
mod chunk_tests {
    use super::*;

    #[test]
    fn short_text_is_one_pair() {
        assert_eq!(plan_chunks("hello"), vec![TypingChunk::Text("hello")]);
    }

    #[test]
    fn controls_split_runs_and_stay_real_keys() {
        assert_eq!(
            plan_chunks("a\tb\n"),
            vec![
                TypingChunk::Text("a"),
                TypingChunk::Control('\t'),
                TypingChunk::Text("b"),
                TypingChunk::Control('\n'),
            ]
        );
    }

    /// Windows text ends a line with two characters for one press of Return. A
    /// second Return submits again or adds an empty line.
    #[test]
    fn a_windows_line_ending_is_one_return() {
        let returns = |text| {
            plan_chunks(text)
                .iter()
                .filter(|chunk| !matches!(chunk, TypingChunk::Text(_)))
                .count()
        };
        for (text, expected) in [
            ("a\r\nb", 1),
            ("\r\n", 1),
            ("a\r\n\r\nb", 2),
            ("a\rb\nc", 2),
            ("\r\r\n", 2),
            ("\n\r", 2),
            ("\n\n", 2),
        ] {
            assert_eq!(returns(text), expected, "{text:?}");
        }
    }

    /// Callers compare the characters sent with the length of their text.
    #[test]
    fn every_plan_presses_one_return_and_accounts_for_every_character() {
        use TypingChunk::{Control, CrLf, Text};
        let text = "ab\r\n😀\t\r";
        let batched = [Text("ab"), CrLf, Text("😀"), Control('\t'), Control('\r')];
        let single = [
            Text("a"),
            Text("b"),
            CrLf,
            Text("😀"),
            Control('\t'),
            Control('\r'),
        ];
        assert_eq!(plan_chunks(text), batched);
        assert_eq!(plan_single_characters(text), single);
        for plan in [plan_chunks(text), plan_single_characters(text)] {
            let sent: usize = plan.iter().map(TypingChunk::chars).sum();
            assert_eq!(sent, text.chars().count());
        }

        let pressed: Vec<u16> = plan_physical_keys("a\r\nb\n")
            .unwrap()
            .iter()
            .map(|press| press[0].key_code)
            .collect();
        let code = |key| key_name_to_code(key).unwrap();
        assert_eq!(
            pressed,
            [code("a"), code("return"), code("b"), code("return")]
        );
    }

    #[test]
    fn long_text_chunks_never_exceed_the_unit_limit_and_round_trip() {
        let text = "x".repeat(100) + "é😀日本語" + &"y".repeat(33);
        let chunks = plan_chunks(&text);
        let mut joined = String::new();
        for c in &chunks {
            let TypingChunk::Text(t) = c else { panic!() };
            assert!(t.encode_utf16().count() <= MAX_UNICODE_UNITS_PER_EVENT);
            joined.push_str(t);
        }
        assert_eq!(joined, text);
        assert!(chunks.len() < text.chars().count() / 8);
    }

    #[test]
    fn astral_characters_are_not_split() {
        let text = "😀".repeat(9); // 18 units
        let chunks = plan_chunks(&text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], TypingChunk::Text(&"😀".repeat(8)));
    }

    #[test]
    fn empty_text_is_no_chunks() {
        assert!(plan_chunks("").is_empty());
    }
}

#[cfg(test)]
mod unicode_typing_tests {
    use super::*;
    use core_graphics::event::{CGEventType, EventField};

    #[test]
    fn char_key_events_attach_unicode_payload_on_key_code_zero_with_null_flags() {
        let source = agent_event_source().unwrap();
        let samples = [
            'a', 'f', 'o', 'x', 'z', 'A', 'E', 'Z', '0', '9', ' ', '!', '@', '?', '_', ':', '"',
            '~', '/', '\\', 'é', 'ß', '敏', '捷', '日', '€', '😀',
        ];
        for ch in samples {
            let expected: String = std::iter::once(ch).collect();
            let expected_utf16: Vec<u16> = ch.encode_utf16(&mut [0; 2]).to_vec();
            let (down, up) = char_key_events(&source, ch).unwrap();
            for (event, kind) in [(&down, CGEventType::KeyDown), (&up, CGEventType::KeyUp)] {
                assert_eq!(event.get_type() as u32, kind as u32, "{ch:?}");
                assert_eq!(
                    event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
                    0,
                    "printable {ch:?} must stay on key code 0 so IMEs do not hijack a bare virtual key"
                );
                assert_eq!(
                    event.get_flags(),
                    CGEventFlags::CGEventFlagNull,
                    "printable {ch:?} must carry zero modifier flags so Shift never leaks"
                );
                assert_eq!(
                    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                    crate::input::source::AGENT_EVENT_SOURCE_USER_DATA,
                    "{ch:?}"
                );
                let utf16 = pid_sink::event_utf16(event);
                assert_eq!(utf16, expected_utf16, "{ch:?}");
                assert_eq!(String::from_utf16(&utf16).unwrap(), expected, "{ch:?}");
            }
        }
    }

    #[test]
    fn char_key_events_keep_real_return_and_tab_key_codes() {
        let source = agent_event_source().unwrap();
        let return_code = i64::from(key_name_to_code("return").unwrap());
        let tab_code = i64::from(key_name_to_code("tab").unwrap());
        for (ch, expected_code) in [('\n', return_code), ('\r', return_code), ('\t', tab_code)] {
            let (down, up) = char_key_events(&source, ch).unwrap();
            for (event, kind) in [(&down, CGEventType::KeyDown), (&up, CGEventType::KeyUp)] {
                assert_eq!(event.get_type() as u32, kind as u32, "{ch:?}");
                assert_eq!(
                    event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
                    expected_code,
                    "{ch:?}"
                );
                assert_eq!(event.get_flags(), CGEventFlags::CGEventFlagNull, "{ch:?}");
            }
        }
    }

    #[test]
    fn type_text_while_chars_sends_single_character_unicode_events_even_at_zero_delay() {
        let capture = pid_sink::Capture::start();
        let sent = type_text_while_chars(4242, "fox 敏捷0", 0, || true).unwrap();
        assert_eq!(sent, 7);

        let events = capture.events();
        assert_eq!(events.len(), 14);
        let expected_chars = ["f", "o", "x", " ", "敏", "捷", "0"];
        for (pair, expected) in events.chunks_exact(2).zip(expected_chars) {
            let [down, up] = pair else { unreachable!() };
            assert!(down.key_down);
            assert!(!up.key_down);
            for event in [down, up] {
                assert_eq!(event.pid, 4242);
                assert_eq!(
                    event.key_code, 0,
                    "must not emit bare key code for {expected:?}"
                );
                assert_eq!(event.flags, CGEventFlags::CGEventFlagNull);
                assert_eq!(
                    event.user_data,
                    crate::input::source::AGENT_EVENT_SOURCE_USER_DATA
                );
                assert_eq!(
                    event.utf16.len(),
                    1,
                    "BMP {expected:?} must be one UTF-16 unit so background Chromium uses kChar"
                );
                assert_eq!(event.text(), expected);
            }
        }
    }

    #[test]
    fn type_text_while_chars_preserves_spaces_and_control_key_codes() {
        let capture = pid_sink::Capture::start();
        let sent = type_text_while_chars(7, "a b\tc\nd\re", 0, || true).unwrap();
        assert_eq!(sent, 9);

        let events = capture.events();
        assert_eq!(events.len(), 18);
        let return_code = key_name_to_code("return").unwrap();
        let tab_code = key_name_to_code("tab").unwrap();
        let expected: [(u16, Option<&str>); 9] = [
            (0, Some("a")),
            (0, Some(" ")),
            (0, Some("b")),
            (tab_code, None),
            (0, Some("c")),
            (return_code, None),
            (0, Some("d")),
            (return_code, None),
            (0, Some("e")),
        ];
        for (pair, (code, text)) in events.chunks_exact(2).zip(expected) {
            assert!(pair[0].key_down && !pair[1].key_down);
            for event in pair {
                assert_eq!(event.key_code, code);
                assert_eq!(event.flags, CGEventFlags::CGEventFlagNull);
                if let Some(text) = text {
                    assert_eq!(event.text(), text);
                }
            }
        }
    }

    #[test]
    fn a_windows_line_ending_posts_one_return_and_counts_as_sent() {
        let return_code = key_name_to_code("return").unwrap();
        for delay_ms in [0, 1] {
            let capture = pid_sink::Capture::start();
            let sent = type_text_while(7, "a\r\nb", delay_ms, || true).unwrap();
            assert_eq!(sent, 4);
            let pressed: Vec<u16> = capture
                .events()
                .iter()
                .filter(|event| event.key_down)
                .map(|event| event.key_code)
                .collect();
            assert_eq!(pressed, [0, return_code, 0]);
        }
    }

    #[test]
    fn type_text_while_batches_unicode_at_zero_delay_and_splits_when_paced() {
        let capture = pid_sink::Capture::start();
        let sent = type_text_while(101, "fox 敏捷0", 0, || true).unwrap();
        assert_eq!(sent, 7);
        let events = capture.events();
        assert_eq!(events.len(), 2);
        assert!(events[0].key_down && !events[1].key_down);
        for event in &events {
            assert_eq!(event.pid, 101);
            assert_eq!(event.key_code, 0);
            assert_eq!(event.flags, CGEventFlags::CGEventFlagNull);
            assert_eq!(event.text(), "fox 敏捷0");
            assert_eq!(event.utf16.len(), 7);
        }
        drop(capture);

        let capture = pid_sink::Capture::start();
        let sent = type_text_while(101, "fox 敏捷0", 1, || true).unwrap();
        assert_eq!(sent, 7);
        let events = capture.events();
        assert_eq!(events.len(), 14);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.key_down)
                .map(pid_sink::RecordedKeyEvent::text)
                .collect::<Vec<_>>(),
            vec!["f", "o", "x", " ", "敏", "捷", "0"]
        );
    }

    #[test]
    fn type_text_while_chars_keeps_surrogate_pairs_intact_and_handles_empty() {
        let capture = pid_sink::Capture::start();
        assert_eq!(type_text_while_chars(5, "", 0, || true).unwrap(), 0);
        assert!(capture.events().is_empty());

        let sent = type_text_while_chars(5, "a😀b", 0, || true).unwrap();
        assert_eq!(sent, 3);
        let downs: Vec<_> = capture
            .events()
            .into_iter()
            .filter(|event| event.key_down)
            .collect();
        assert_eq!(downs.len(), 3);
        assert_eq!(downs[0].utf16.len(), 1);
        assert_eq!(downs[0].text(), "a");
        assert_eq!(downs[1].utf16.len(), 2);
        assert_eq!(downs[1].text(), "😀");
        assert_eq!(downs[2].utf16.len(), 1);
        assert_eq!(downs[2].text(), "b");
    }

    #[test]
    fn type_text_while_and_chars_stop_before_refused_event() {
        let capture = pid_sink::Capture::start();
        let mut checks = 0;
        let sent = type_text_while_chars(9, "fox 敏捷0", 0, || {
            checks += 1;
            checks <= 3
        })
        .unwrap();
        assert_eq!(sent, 3);
        assert_eq!(checks, 4);
        assert_eq!(capture.events().len(), 6);
        assert_eq!(
            capture
                .events()
                .iter()
                .filter(|event| event.key_down)
                .map(pid_sink::RecordedKeyEvent::text)
                .collect::<Vec<_>>(),
            vec!["f", "o", "x"]
        );
        drop(capture);

        let capture = pid_sink::Capture::start();
        let mut checks = 0;
        let sent = type_text_while(9, "ab\ncd", 0, || {
            checks += 1;
            checks <= 2
        })
        .unwrap();
        assert_eq!(sent, 3);
        assert_eq!(checks, 3);
        let events = capture.events();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].text(), "ab");
        assert_eq!(events[2].key_code, key_name_to_code("return").unwrap());
    }
}
