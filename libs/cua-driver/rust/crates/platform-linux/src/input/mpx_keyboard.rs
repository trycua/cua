// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Focus-free keyboard delivery on X11 via XInput2 MPX: a second master
//! keyboard with its own focus, fed by a uinput slave.
//!
//! X11 has exactly one *core* keyboard focus, which is why XTest (real input,
//! but always to the core focus) cannot type into a background window, and
//! why the toolkits that ignore `send_event` (GTK, LibreOffice VCL, Qt,
//! Chromium) drop the XSendEvent alternative. MPX lifts the single-focus
//! limit: every master keyboard carries its own focus window
//! (`XISetFocus`), and key events from a slave attached to that master are
//! delivered — as real, non-synthetic XI2 *and* core events — to that master's
//! focus, while the user's core keyboard, its focus and the pointer stay
//! untouched. XTEST slaves cannot be re-attached to another master, so the
//! slave is a uinput keyboard hot-added through udev/libinput.
//!
//! Lifecycle mirrors the MPX pointer click: the master pair is created (or
//! reused) for the session, the keyboard slave is attached, the target window
//! is focused for that master only, keys are emitted, delivery is confirmed
//! through the server's raw key events, and the pair is torn down again so a
//! non-MPX-aware WM never sees a lingering foreign master.

use super::*;
use crate::x11_mpx_pool::UINPUT_KEYBOARD_SUFFIX;
use x11rb::protocol::xproto::{ConnectionExt as _, GetKeyboardMappingReply};

/// Structured `path` reported for a delivery through the virtual master keyboard.
pub const MPX_UINPUT_PATH: &str = "mpx_uinput";
/// evdev keycodes are X keycodes minus this offset (X reserves 0..=7).
const X_KEYCODE_OFFSET: u16 = 8;
/// Highest evdev key code the uinput keyboard advertises (KEY_* range below
/// the BTN_* block at 0x100, so libinput classifies it as a keyboard only).
const MAX_EVDEV_KEY: u16 = 0xff;
/// How long the server gets to report the awaited key events as raw events
/// before a confirm gives up.
const DELIVERY_CONFIRM_TIMEOUT: Duration = Duration::from_millis(1500);
const UNCONFIRMED_STEPS: usize = 8;

/// A session's plugged-in uinput keyboard and the id the X server gave its
/// slave device. A session has a keyboard exactly while it is in
/// [`uinput_keyboards`]: [`plugged_keyboard`] adds it once it is warm,
/// [`unplug_keyboard`] drops it (used when a call ends with unread keys so the
/// kernel discards whatever the server has not read), and [`park_keyboard`]
/// moves a clean idle keyboard into the process-local pool in pooling mode so
/// later sessions reuse it without a hotplug cycle. See
/// `models/virtual_keyboard.tla`.
pub(super) struct Keyboard {
    device: Mutex<VirtualDevice>,
    slave_id: i32,
    device_name: String,
}

static UINPUT_KEYBOARDS: OnceLock<Mutex<HashMap<String, Arc<Keyboard>>>> = OnceLock::new();
static POOLED_UINPUT_KEYBOARDS: OnceLock<Mutex<SlavePool<Arc<Keyboard>>>> = OnceLock::new();

fn uinput_keyboards() -> &'static Mutex<HashMap<String, Arc<Keyboard>>> {
    UINPUT_KEYBOARDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pooled_uinput_keyboards() -> &'static Mutex<SlavePool<Arc<Keyboard>>> {
    POOLED_UINPUT_KEYBOARDS.get_or_init(|| Mutex::new(SlavePool::new()))
}

pub(super) fn take_keyboard(cursor_id: &str) -> Option<Arc<Keyboard>> {
    uinput_keyboards().lock().unwrap().remove(cursor_id)
}

pub(super) fn unplug_keyboard(cursor_id: &str) {
    let _ = take_keyboard(cursor_id);
}

pub(super) fn park_keyboard(keyboard: Arc<Keyboard>) {
    pooled_uinput_keyboards().lock().unwrap().push(ParkedSlave {
        slave_id: keyboard.slave_id,
        device_name: keyboard.device_name.clone(),
        device: keyboard,
    });
}

fn slave_keyboard_name(master_name: &str) -> String {
    format!("{master_name}{UINPUT_KEYBOARD_SUFFIX}")
}

/// The keyboard route needs exactly what the MPX pointer route needs: a real
/// Xorg with udev/libinput hotplug and a writable `/dev/uinput`.
pub fn real_keyboard_input_available() -> bool {
    real_pointer_input_available()
}

/// One evdev key transition for the uinput keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyStep {
    pub evdev_code: u16,
    pub press: bool,
}

impl KeyStep {
    fn x_keycode(self) -> u8 {
        (self.evdev_code + X_KEYCODE_OFFSET) as u8
    }
}

/// X keycode → evdev code. X keycodes below 8 have no evdev counterpart.
pub(super) fn evdev_code_for_x_keycode(keycode: u8) -> Option<u16> {
    let keycode = u16::from(keycode);
    (keycode >= X_KEYCODE_OFFSET && keycode - X_KEYCODE_OFFSET <= MAX_EVDEV_KEY)
        .then(|| keycode - X_KEYCODE_OFFSET)
}

/// Keysym for a typed character: Latin-1 keysyms are the codepoint, everything
/// above is the Unicode keysym; `\n` and `\t` become Return and Tab.
#[cfg(test)]
pub(super) fn keysym_for_char(ch: char) -> u32 {
    crate::x11_text_plan::keysym_for_char(ch)
}

/// Press/release steps for one key at `keycode`, wrapped in Shift when the
/// keysym lives in the shifted column and Shift is not already held.
fn tap_steps(keycode: u8, needs_shift: bool, shift: Option<u16>, steps: &mut Vec<KeyStep>) {
    let Some(code) = evdev_code_for_x_keycode(keycode) else {
        return;
    };
    let shift = if needs_shift { shift } else { None };
    if let Some(shift) = shift {
        steps.push(KeyStep {
            evdev_code: shift,
            press: true,
        });
    }
    steps.push(KeyStep {
        evdev_code: code,
        press: true,
    });
    steps.push(KeyStep {
        evdev_code: code,
        press: false,
    });
    if let Some(shift) = shift {
        steps.push(KeyStep {
            evdev_code: shift,
            press: false,
        });
    }
}

/// Plan the evdev transitions that type `text` under `mapping`, resolving
/// characters missing from the keymap through `remap` (a spare-keycode
/// allocator) INLINE, one character at a time, so a mixed-script string
/// (an in-map prefix, a character needing remap, more in-map text) keeps its
/// original order in `steps` — remapping a character never defers it behind
/// the characters that came after it in `text`.
#[cfg(test)]
pub(super) fn plan_text_with_fallback<G>(
    mapping: &GetKeyboardMappingReply,
    shift_x_keycode: Option<u8>,
    text: &str,
    remap: impl FnMut(char, &mut GetKeyboardMappingReply) -> Result<(u8, Option<G>)>,
) -> Result<(Vec<KeyStep>, Vec<G>)> {
    let shift = shift_x_keycode.and_then(evdev_code_for_x_keycode);
    let mut steps = Vec::with_capacity(text.len() * 2);
    let guards = type_text_with_preflight(text, mapping, remap, |keycode, needs_shift| {
        tap_steps(keycode, needs_shift, shift, &mut steps);
        Ok(())
    })?;
    Ok((steps, guards))
}

/// Convert one [`crate::x11_text_plan::PlannedBatch`]'s keys into evdev
/// transitions plus the sorted step indices after which the sender must flush
/// and pause before crossing an ASCII / non-ASCII (or borrowed-keycode)
/// boundary.
fn plan_batch_steps(
    keys: &[crate::x11_text_plan::PlannedKey],
    shift_x_keycode: Option<u8>,
) -> (Vec<KeyStep>, Vec<usize>) {
    let shift = shift_x_keycode.and_then(evdev_code_for_x_keycode);
    let mut steps = Vec::with_capacity(keys.len() * 2);
    let mut boundaries = Vec::new();
    for key in keys {
        if key.flush_before {
            if let Some(last) = steps.len().checked_sub(1) {
                if boundaries.last() != Some(&last) {
                    boundaries.push(last);
                }
            }
        }
        tap_steps(key.keycode, key.needs_shift, shift, &mut steps);
    }
    (steps, boundaries)
}

/// Plan a chord: modifiers pressed in order, the key tapped (with Shift when
/// its keysym is shifted and Shift was not requested), modifiers released in
/// reverse order — the same ordering physical input produces.
pub(super) fn plan_chord(
    modifier_x_keycodes: &[u8],
    key_x_keycode: u8,
    key_needs_shift: bool,
    shift_x_keycode: Option<u8>,
) -> Vec<KeyStep> {
    let modifiers: Vec<u16> = modifier_x_keycodes
        .iter()
        .filter_map(|&keycode| evdev_code_for_x_keycode(keycode))
        .collect();
    let shift = shift_x_keycode.and_then(evdev_code_for_x_keycode);
    let shift_requested = shift.is_some_and(|shift| modifiers.contains(&shift));
    let mut steps = Vec::with_capacity(modifiers.len() * 2 + 4);
    for &code in &modifiers {
        steps.push(KeyStep {
            evdev_code: code,
            press: true,
        });
    }
    tap_steps(
        key_x_keycode,
        key_needs_shift && !shift_requested,
        shift,
        &mut steps,
    );
    for &code in modifiers.iter().rev() {
        steps.push(KeyStep {
            evdev_code: code,
            press: false,
        });
    }
    steps
}

/// What the virtual-keyboard route could observe about its own delivery.
/// Nothing here reads the application's state back (that stays the caller's
/// screenshot/AT-SPI job); it only says the events went where they were aimed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardDeliveryReport {
    /// The target window still owned the virtual master keyboard's focus
    /// after the last key event.
    pub virtual_focus_held: bool,
    /// `XGetInputFocus` (the user's core focus) was identical before and after.
    pub core_focus_unchanged: bool,
    /// The server reported every emitted key transition as a raw event.
    pub delivery_confirmed: bool,
    /// Key transitions emitted through the uinput slave.
    pub key_events: usize,
    /// Characters that have no keycode in the current keymap and could not be
    /// hosted on a spare keycode either.
    pub skipped_characters: Vec<char>,
    /// What the background focus guard observed and restored around the
    /// delivery (attached by the tool layer; `None` when it did not run).
    pub focus_guard: Option<super::focus_guard::FocusGuardReport>,
    /// Stuck input the virtual master still held from an earlier aborted
    /// action and that was released before this delivery (`button1`,
    /// `modifiers(...)`); see `release_stuck_virtual_input`.
    pub released_stuck: Vec<String>,
    /// Route name: [`MPX_UINPUT_PATH`], or [`super::XTEST_CORE_GRAB_PATH`]
    /// when the target's own popup held the keyboard grab and the keys went
    /// through the core keyboard instead.
    pub path: &'static str,
    /// The popup whose grab chose the core-keyboard route.
    pub grab_popup: Option<super::PopupWindow>,
}

impl KeyboardDeliveryReport {
    pub fn to_json(&self) -> serde_json::Value {
        let mut json = serde_json::json!({
            "path": self.path,
            "virtual_focus_held": self.virtual_focus_held,
            "core_focus_unchanged": self.core_focus_unchanged,
            "delivery_confirmed": self.delivery_confirmed,
            "key_events": self.key_events,
            "skipped_characters": self.skipped_characters.iter().collect::<String>(),
        });
        if let Some(guard) = &self.focus_guard {
            for (key, value) in guard.to_json().as_object().into_iter().flatten() {
                json[key] = value.clone();
            }
            if let Some(item) = guard.evidence_item() {
                json["evidence"] = serde_json::json!([item]);
            }
        }
        if !self.released_stuck.is_empty() {
            json["released_stuck_input"] = serde_json::json!(self.released_stuck);
        }
        if let Some(popup) = &self.grab_popup {
            json["grab_popup"] = popup.to_json();
        }
        json
    }

    /// How the keys travelled, for the tool text: the virtual master
    /// keyboard, or the core keyboard under the target's own popup grab.
    pub fn route_phrase(&self) -> String {
        match &self.grab_popup {
            Some(popup) => format!(
                "on the core keyboard, which the target's own {} holds grabbed (path={}; \
                 core focus and active window verified {})",
                popup.describe(),
                self.path,
                if self.core_focus_unchanged {
                    "unchanged"
                } else {
                    "CHANGED — check with a screenshot"
                }
            ),
            None => format!(
                "through a virtual master keyboard (path={}, focus untouched)",
                self.path
            ),
        }
    }

    /// Sentences for the tool text: any focus change the guard saw, and any
    /// stuck input released before delivery (empty when nothing to say).
    pub fn delivery_notes(&self) -> String {
        let mut notes = self
            .focus_guard
            .as_ref()
            .map(|guard| guard.summary())
            .unwrap_or_default();
        if !self.released_stuck.is_empty() {
            notes.push_str(&format!(
                " Released stuck virtual input left by an earlier action before delivering: {}.",
                self.released_stuck.join(", ")
            ));
        }
        notes
    }
}

fn create_uinput_keyboard(name: &str) -> Result<VirtualDevice> {
    guarded_uinput_creation(name, |name| {
        let mut keys = AttributeSet::<Key>::new();
        // Every KEY_* code the X keycode range can address, so any keycode the
        // server's keymap resolves to can be emitted, including the modifiers.
        for code in 1..=MAX_EVDEV_KEY {
            keys.insert(Key::new(code));
        }
        Ok(evdev::uinput::VirtualDeviceBuilder::new()?
            .name(name)
            .with_keys(&keys)?
            .build()?)
    })
}

/// The session's plugged-in keyboard, reusing a live parked keyboard from the
/// process-local pool in pooling mode or plugging a fresh one in when none is
/// available; creates or claims the master pair through `ensure_master_pointer`
/// when needed.
fn plugged_keyboard(cursor_id: &str) -> Result<(MasterPointerIds, Arc<Keyboard>)> {
    let ids = ensure_master_pointer(cursor_id)?;
    if let Some(keyboard) = uinput_keyboards().lock().unwrap().get(cursor_id).cloned() {
        return Ok((ids, keyboard));
    }

    let display = open_display()?;
    let result = (|| -> Result<(MasterPointerIds, Arc<Keyboard>)> {
        let devices = xi2_query_devices_info(display)?;
        if !devices.iter().any(|device| {
            device.device_id == ids.keyboard_id && device.use_ == x11::xinput2::XIMasterKeyboard
        }) {
            bail!("master keyboard {} vanished", ids.keyboard_id);
        }
        let reused = if MasterMode::current().takes_from_pool() {
            pooled_uinput_keyboards().lock().unwrap().take_matching(
                &devices,
                x11::xinput2::XISlaveKeyboard,
                ids.keyboard_id,
            )
        } else {
            None
        };
        if let Some((parked, attachment)) = reused {
            let keyboard = parked.device;
            if x11_mpx_pool::needs_reattach(attachment, ids.keyboard_id) {
                attach_slave_to_master(display, keyboard.slave_id, ids.keyboard_id)?;
                disable_key_repeat(display, keyboard.slave_id)?;
                warm_up_keyboard(display, cursor_id, keyboard.clone())?;
            }
            uinput_keyboards()
                .lock()
                .unwrap()
                .insert(cursor_id.to_owned(), keyboard.clone());
            return Ok((ids, keyboard));
        }

        // Derive the slave name from this process's own owner/nonce rather than
        // the pooled master's name so two processes sharing a pooled master
        // pair never collide on an already-parked uinput keyboard.
        let base = master_pointer_name(cursor_id);
        let device_name = normalize_uinput_device_name(&slave_keyboard_name(&base));
        // A keyboard unplugged by an earlier call can still be listed under
        // this name; never attach it in place of the new one.
        let deadline = crate::interaction::operation_deadline(Duration::from_secs(5));
        while xi2_query_devices(display)?
            .iter()
            .any(|(_, _, name)| *name == device_name)
        {
            if std::time::Instant::now() >= deadline {
                bail!("the unplugged '{device_name}' is still listed");
            }
            crate::interaction::pause(Duration::from_millis(20));
        }
        let device = Mutex::new(create_uinput_keyboard(&device_name)?);
        let slave_id = wait_for_slave_id(
            display,
            &device_name,
            x11::xinput2::XISlaveKeyboard,
            Duration::from_secs(5),
        )?;
        attach_slave_to_master(display, slave_id, ids.keyboard_id)?;
        disable_key_repeat(display, slave_id)?;
        let keyboard = Arc::new(Keyboard {
            device,
            slave_id,
            device_name,
        });
        warm_up_keyboard(display, cursor_id, keyboard.clone())?;
        uinput_keyboards()
            .lock()
            .unwrap()
            .insert(cursor_id.to_owned(), keyboard.clone());
        Ok((ids, keyboard))
    })();
    unsafe { x11::xlib::XCloseDisplay(display) };
    result
}

/// Turn off the server's key repeat (XKB `RepeatKeys`) for the keyboard.
/// The driver writes every transition itself. A server that has read a press
/// and stalls before the release would otherwise repeat the key on its own.
fn disable_key_repeat(display: *mut x11::xlib::Display, slave_keyboard_id: i32) -> Result<()> {
    const REPEAT_KEYS: std::os::raw::c_uint = 1;
    const ALL_CONTROLS: std::os::raw::c_ulong = 0xF800_1FFF;
    let device = slave_keyboard_id as std::os::raw::c_uint;
    // SAFETY: display is open. desc is null-checked, owned here and freed
    // with its controls before the block ends.
    let repeats = unsafe {
        let previous = x11::xlib::XSetErrorHandler(Some(ignore_x_error));
        x11::xlib::XkbChangeEnabledControls(display, device, REPEAT_KEYS, 0);
        let desc = x11::xlib::XkbAllocKeyboard();
        let mut repeats = true;
        if !desc.is_null() {
            (*desc).device_spec = device as u16;
            if x11::xlib::XkbGetControls(display, ALL_CONTROLS, desc) == 0
                && !(*desc).ctrls.is_null()
            {
                repeats = (*(*desc).ctrls).enabled_ctrls & REPEAT_KEYS != 0;
            }
            x11::xlib::XkbFreeKeyboard(desc, 0, 1);
        }
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(previous);
        repeats
    };
    if repeats {
        bail!("could not turn off key repeat on the virtual keyboard {slave_keyboard_id}");
    }
    Ok(())
}

/// The key a new keyboard taps to warm up: evdev `KEY_UNKNOWN`, `NoSymbol` in
/// every evdev keymap, so it types nothing anywhere. No text borrows it
/// (`is_spare_keycode`), so it stays that way.
pub(super) const WARM_UP_X_KEYCODE: u8 = crate::x11_text_plan::WARM_UP_X_KEYCODE;
const WARM_UP_EVDEV_CODE: u16 = WARM_UP_X_KEYCODE as u16 - X_KEYCODE_OFFSET;

/// The first key events of a freshly hot-plugged keyboard were observed to
/// vanish (the master switches to the slave's keymap on its first event and
/// clients only learn about the new master from the hierarchy event queued
/// ahead of the keys). Tap a symbol-less key through the whole pipeline and
/// wait until the server reports it back, so the real text starts on a warm
/// device with nothing unread.
fn warm_up_keyboard(
    display: *mut x11::xlib::Display,
    cursor_id: &str,
    keyboard: Arc<Keyboard>,
) -> Result<()> {
    let mut probe = Delivery::begin(display, cursor_id, keyboard)?;
    for press in [true, false] {
        probe.write(KeyStep {
            evdev_code: WARM_UP_EVDEV_CODE,
            press,
        })?;
        sleep(Duration::from_millis(KEY_DELAY_MS));
    }
    if !probe.read_all() {
        bail!(
            "virtual keyboard: the X server did not report the new keyboard's warm-up key \
             within {DELIVERY_CONFIRM_TIMEOUT:?}"
        );
    }
    // Give clients a beat to process the hierarchy/keymap change.
    sleep(Duration::from_millis(120));
    Ok(())
}

/// Shift keycode from the server's modifier map (modifier index 0).
fn shift_keycode(conn: &RustConnection) -> Option<u8> {
    let modmap = conn.get_modifier_mapping().ok()?.reply().ok()?;
    let per = modmap.keycodes_per_modifier() as usize;
    modmap
        .keycodes
        .get(..per)
        .and_then(|shift| shift.iter().copied().find(|&keycode| keycode != 0))
}

fn xi_get_focus(display: *mut x11::xlib::Display, device_id: i32) -> Option<x11::xlib::Window> {
    let mut focus: x11::xlib::Window = 0;
    let rc = unsafe { x11::xinput2::XIGetFocus(display, device_id, &mut focus) };
    (rc == 0).then_some(focus)
}

fn core_focus(display: *mut x11::xlib::Display) -> x11::xlib::Window {
    let mut focus: x11::xlib::Window = 0;
    let mut revert_to = 0;
    unsafe { x11::xlib::XGetInputFocus(display, &mut focus, &mut revert_to) };
    focus
}

/// Select raw key events on the root window for `device_id` so the server's
/// processing of our own key transitions can be observed on `display`.
fn select_raw_key_events(display: *mut x11::xlib::Display, device_id: i32) -> Result<()> {
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let mut mask_bits = vec![0u8; xi_mask_len()];
    x11::xinput2::XISetMask(&mut mask_bits, x11::xinput2::XI_RawKeyPress);
    x11::xinput2::XISetMask(&mut mask_bits, x11::xinput2::XI_RawKeyRelease);
    let mut evmask = x11::xinput2::XIEventMask {
        deviceid: device_id,
        mask_len: mask_bits.len() as std::os::raw::c_int,
        mask: mask_bits.as_mut_ptr(),
    };
    let rc = unsafe { x11::xinput2::XISelectEvents(display, root, &mut evmask, 1) };
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XISelectEvents(raw keys) failed with status {rc}");
    }
    Ok(())
}

/// Wait until `deadline` for the server to report a raw key event from the
/// slave keyboard `slave_id`. False when none arrives.
fn next_raw_key(
    display: *mut x11::xlib::Display,
    xi_opcode: std::os::raw::c_int,
    slave_id: i32,
    deadline: std::time::Instant,
) -> bool {
    while std::time::Instant::now() < deadline {
        if unsafe { x11::xlib::XPending(display) } == 0 {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            let mut socket = libc::pollfd {
                // SAFETY: display is the open connection the caller passes in.
                fd: unsafe { x11::xlib::XConnectionNumber(display) },
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
            // SAFETY: socket is one valid pollfd that outlives the call.
            unsafe { libc::poll(&mut socket, 1, timeout) };
            continue;
        }
        let mut ev: x11::xlib::XEvent = unsafe { std::mem::zeroed() };
        unsafe { x11::xlib::XNextEvent(display, &mut ev) };
        if ev.get_type() != x11::xlib::GenericEvent {
            continue;
        }
        let mut cookie = unsafe { ev.generic_event_cookie };
        if cookie.extension != xi_opcode {
            continue;
        }
        if cookie.evtype != x11::xinput2::XI_RawKeyPress
            && cookie.evtype != x11::xinput2::XI_RawKeyRelease
        {
            continue;
        }
        if unsafe { x11::xlib::XGetEventData(display, &mut cookie) } == 0 {
            continue;
        }
        let raw = cookie.data as *const x11::xinput2::XIRawEvent;
        // SAFETY: XGetEventData filled cookie.data, which stays valid until XFreeEventData.
        let ours = unsafe { raw.as_ref() }.is_some_and(|raw| raw.deviceid == slave_id);
        unsafe { x11::xlib::XFreeEventData(display, &mut cookie) };
        if ours {
            return true;
        }
    }
    false
}

/// One call's use of a keyboard: the key transitions it wrote, how many of
/// them the server has reported back, and the keys it left down. Dropping it
/// releases those keys and, when a written transition is still unread,
/// unplugs the keyboard. So a keyboard that stays plugged in has no key down
/// and nothing unread, and the next call's count starts from zero.
struct Delivery<'a> {
    display: *mut x11::xlib::Display,
    xi_opcode: std::os::raw::c_int,
    cursor_id: &'a str,
    keyboard: Arc<Keyboard>,
    written: usize,
    read: usize,
    down: Vec<u16>,
}

impl<'a> Delivery<'a> {
    fn begin(
        display: *mut x11::xlib::Display,
        cursor_id: &'a str,
        keyboard: Arc<Keyboard>,
    ) -> Result<Self> {
        let xi_opcode = xinput_opcode(display)
            .ok_or_else(|| anyhow!("virtual keyboard delivery requires XInput2"))?;
        select_raw_key_events(display, keyboard.slave_id)?;
        Ok(Self {
            display,
            xi_opcode,
            cursor_id,
            keyboard,
            written: 0,
            read: 0,
            down: Vec::new(),
        })
    }

    fn write(&mut self, step: KeyStep) -> Result<()> {
        let event = [InputEvent::new(
            EventType::KEY,
            step.evdev_code,
            i32::from(step.press),
        )];
        let mut device = self.keyboard.device.lock().unwrap();
        // A call that ran out of time presses nothing more, but always releases.
        let emitted = if step.press {
            super::action::admit(|| device.emit(&event))?
        } else {
            device.emit(&event)
        };
        // A failed write may still have reached the kernel, so it counts.
        self.written += 1;
        self.down.retain(|code| *code != step.evdev_code);
        if step.press {
            self.down.push(step.evdev_code);
        }
        Ok(emitted?)
    }

    /// Count the keyboard's raw key events until the server has reported
    /// every written transition. False when it reports none for
    /// [`DELIVERY_CONFIRM_TIMEOUT`].
    fn read_all(&mut self) -> bool {
        while self.read < self.written {
            let deadline = std::time::Instant::now() + DELIVERY_CONFIRM_TIMEOUT;
            if !next_raw_key(
                self.display,
                self.xi_opcode,
                self.keyboard.slave_id,
                deadline,
            ) {
                return false;
            }
            self.read += 1;
        }
        true
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        // Never end with keys down: a held modifier would chord every later
        // key of this session.
        for code in std::mem::take(&mut self.down).into_iter().rev() {
            let _ = self.write(KeyStep {
                evdev_code: code,
                press: false,
            });
        }
        if self.read < self.written {
            unplug_keyboard(self.cursor_id);
        }
    }
}

/// Everything the planners need from the server's keymap, resolved once per
/// call on a short-lived x11rb connection (the same helpers the XSendEvent and
/// XTest routes use, so keycode choice is identical across routes).
struct Keymap {
    conn: RustConnection,
    mapping: GetKeyboardMappingReply,
    shift: Option<u8>,
}

impl Keymap {
    fn load() -> Result<Self> {
        let (conn, _) = connect_x11_for_input()?;
        let mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
        let shift = shift_keycode(&conn);
        Ok(Self {
            conn,
            mapping,
            shift,
        })
    }
}

/// Take the MPX operation lock for a call on `session`, or, with no session,
/// for the live session whose click opened the `target_window` popup.
fn session_guard(
    session: Option<&str>,
    target_window: u64,
) -> Result<(std::sync::MutexGuard<'static, ()>, String)> {
    match session {
        Some(cursor_id) => Ok((mpx_op_guard(cursor_id), cursor_id.to_owned())),
        None => popup_owner_guard(target_window),
    }
}

/// Pauses between the steps of one delivery.
#[derive(Clone, Copy)]
struct StepPacing {
    /// After every step.
    step: Duration,
    /// After a release, on top of `step`.
    after_release: Duration,
}

impl StepPacing {
    /// Key chords: the fixed hold.
    fn keys() -> Self {
        Self {
            step: Duration::from_millis(KEY_DELAY_MS),
            after_release: Duration::ZERO,
        }
    }

    /// Text under the `delay_ms` contract: batched delivery has no pauses
    /// (the raw-key confirmation after the last step proves the server read
    /// the batch), paced delivery holds each key and waits `delay_ms`.
    fn for_text(pacing: super::TypePacing) -> Self {
        Self {
            step: pacing.hold(),
            after_release: pacing.gap(),
        }
    }
}

/// Deliver `steps` to `target_window` through the session's virtual master
/// keyboard. The caller holds the session's MPX operation guard. `client`
/// keeps any spare-keycode remaps alive until the server has processed the
/// events and the target has been synced / waited out the idle window.
fn deliver(
    cursor_id: &str,
    target_window: u64,
    steps: &[KeyStep],
    boundaries: &[usize],
    mut client: TextClient<'_>,
    pacing: StepPacing,
    has_extended: bool,
) -> Result<KeyboardDeliveryReport> {
    // The kernel drops a press of a held key and a release of a free one, so
    // the server would never report them and the confirm count would stall.
    let steps = &state_changes(steps);
    let display = open_display()?;
    let result = (|| -> Result<KeyboardDeliveryReport> {
        supports_parallel_pointer_injection(display)?;
        let mut major = 2;
        let mut minor = 3;
        let rc = unsafe { x11::xinput2::XIQueryVersion(display, &mut major, &mut minor) };
        if rc != 0 {
            bail!("XIQueryVersion failed with status {rc}");
        }
        let (ids, keyboard) = plugged_keyboard(cursor_id)?;

        let window = target_window as x11::xlib::Window;
        let core_before = core_focus(display);
        let released_stuck = release_stuck_virtual_input(cursor_id, display, ids, &keyboard.device);
        let mut delivery = Delivery::begin(display, cursor_id, keyboard)?;
        // A BadWindow/BadMatch from XISetFocus (target unmapped meanwhile) must
        // surface as an error, not take the daemon down through Xlib's default
        // handler.
        let previous_handler = unsafe { x11::xlib::XSetErrorHandler(Some(ignore_x_error)) };
        // XISetFocus reports async BadWindow/BadMatch (window not viewable)
        // through the error handler, so a stale GetFocus is the real signal.
        // Retry once — a freshly mapped/raised toplevel can miss the first set.
        let mut focus_taken = false;
        for attempt in 0..2 {
            let rc = unsafe {
                x11::xinput2::XISetFocus(display, ids.keyboard_id, window, x11::xlib::CurrentTime)
            };
            unsafe { x11::xlib::XSync(display, 0) };
            if rc == 0 && xi_get_focus(display, ids.keyboard_id) == Some(window) {
                focus_taken = true;
                break;
            }
            if attempt == 0 {
                sleep(Duration::from_millis(30));
            }
        }
        unsafe { x11::xlib::XSetErrorHandler(previous_handler) };
        if !focus_taken {
            bail!(
                "virtual master keyboard could not take focus on window 0x{target_window:x} \
                 (not viewable, or another client owns the master focus)"
            );
        }

        let mut confirm_at = confirm_points(steps);
        for &boundary in boundaries {
            if boundary + 1 < steps.len() {
                confirm_at.push(boundary);
            }
        }
        confirm_at.sort_unstable();
        confirm_at.dedup();
        for (sent, step) in steps.iter().enumerate() {
            let keycode = step.x_keycode();
            if step.press {
                client.record_recipient(keycode);
            }
            delivery.write(*step)?;
            client.borrowed.mark_sent(keycode);
            let step_pacing = if has_extended || client.borrowed.contains(keycode) {
                StepPacing {
                    step: pacing.step.max(StepPacing::keys().step),
                    ..pacing
                }
            } else {
                pacing
            };
            let pause = if step.press {
                step_pacing.step
            } else {
                step_pacing.step + step_pacing.after_release
            };
            if !pause.is_zero() {
                sleep(pause);
            }
            if confirm_at.binary_search(&sent).is_ok() && !delivery.read_all() {
                bail!(
                    "virtual keyboard: the X server read {} of the first {} characters, \
                     then nothing for {DELIVERY_CONFIRM_TIMEOUT:?}; the rest was not sent",
                    characters(&steps[..delivery.read]),
                    characters(&steps[..=sent])
                );
            }
            if !step.press && boundaries.binary_search(&sent).is_ok() {
                pause_unless_zero(crate::x11_text_plan::boundary_pause(pause));
            }
        }
        let delivery_confirmed = delivery.read_all();
        // The raw event proves the server consumed the transition; give the
        // toolkit a beat to translate it under any temporary remap before the
        // keymap is restored.
        sleep(client.borrowed.idle_left().max(Duration::from_millis(30)));
        let _ = client.conn.get_input_focus()?.reply();
        let virtual_focus_held = xi_get_focus(display, ids.keyboard_id) == Some(window);
        let core_focus_unchanged = core_focus(display) == core_before;
        if !delivery_confirmed {
            tracing::warn!(
                cursor_id,
                "virtual keyboard: server did not report the last key event within {:?}",
                DELIVERY_CONFIRM_TIMEOUT
            );
        }
        Ok(KeyboardDeliveryReport {
            virtual_focus_held,
            core_focus_unchanged,
            delivery_confirmed,
            key_events: steps.len(),
            skipped_characters: Vec::new(),
            focus_guard: None,
            released_stuck,
            path: MPX_UINPUT_PATH,
            grab_popup: None,
        })
    })();
    // The delivery has ended, and unplugged a keyboard with unread keys, so
    // the server reads none of them under the restored keymap.
    drop(client);
    // The master pair is retained for reuse. Per-call teardown would hot-plug
    // a uinput keyboard and churn the XInput hierarchy on every keystroke
    // batch — enough to crash LibreOffice VCL. The pair is released (pooled, or
    // removed under the opt-in) on end_session / idle / startup recovery instead.
    unsafe { x11::xlib::XCloseDisplay(display) };
    result
}

fn state_changes(steps: &[KeyStep]) -> Vec<KeyStep> {
    let mut held = Vec::new();
    steps
        .iter()
        .copied()
        .filter(|step| {
            let was_held = held.contains(&step.evdev_code);
            if step.press {
                held.push(step.evdev_code);
            } else {
                held.retain(|code| *code != step.evdev_code);
            }
            step.press != was_held
        })
        .collect()
}

fn characters(steps: &[KeyStep]) -> usize {
    let mut held = 0usize;
    let mut done = 0;
    for step in steps {
        held = if step.press {
            held + 1
        } else {
            held.saturating_sub(1)
        };
        done += usize::from(!step.press && held == 0);
    }
    done
}

fn confirm_points(steps: &[KeyStep]) -> Vec<usize> {
    let mut points = Vec::new();
    let mut held = 0usize;
    let mut unconfirmed = 0;
    for (index, step) in steps.iter().enumerate() {
        held = if step.press {
            held + 1
        } else {
            held.saturating_sub(1)
        };
        unconfirmed += 1;
        if unconfirmed >= UNCONFIRMED_STEPS && held == 0 && index + 1 < steps.len() {
            points.push(index);
            unconfirmed = 0;
        }
    }
    points
}

/// Type `text` into `target_window` without touching the core focus or the
/// user's pointer. See the module docs for the mechanism.
pub fn send_virtual_keyboard_text(
    cursor_id: &str,
    target_window: u64,
    text: &str,
) -> Result<KeyboardDeliveryReport> {
    send_virtual_keyboard_text_paced(cursor_id, target_window, text, super::TypePacing::default())
}

/// [`send_virtual_keyboard_text`] with the `delay_ms` contract in `pacing`.
pub fn send_virtual_keyboard_text_paced(
    cursor_id: &str,
    target_window: u64,
    text: &str,
    pacing: super::TypePacing,
) -> Result<KeyboardDeliveryReport> {
    keyboard_text(Some(cursor_id), target_window, text, pacing)
}

pub fn send_popup_keyboard_text(popup: u64, text: &str) -> Result<KeyboardDeliveryReport> {
    send_popup_keyboard_text_paced(popup, text, super::TypePacing::default())
}

pub fn send_popup_keyboard_text_paced(
    popup: u64,
    text: &str,
    pacing: super::TypePacing,
) -> Result<KeyboardDeliveryReport> {
    keyboard_text(None, popup, text, pacing)
}

fn keyboard_text(
    session: Option<&str>,
    target_window: u64,
    text: &str,
    pacing: super::TypePacing,
) -> Result<KeyboardDeliveryReport> {
    let (_op, cursor_id) = session_guard(session, target_window)?;
    let keymap = Keymap::load()?;
    // Characters absent from columns 0 and 1 (a sparse layout, an AltGr-only
    // glyph, or a non-Latin glyph) are hosted on spare keycodes, with a guard
    // that restores the map after delivery. plan_single_batch allocates
    // contiguous spares up front in original text order so all bindings commit
    // in the fewest ChangeKeyboardMapping calls and settle before typing.
    let batch = crate::x11_text_plan::plan_single_batch(
        text,
        keymap.mapping.keysyms_per_keycode,
        &keymap.mapping.keysyms,
    )?;
    let mut client = TextClient::new(&keymap.conn, Some(target_window as Window));
    client.bind_batch(keymap.mapping.keysyms_per_keycode, &batch.bindings)?;
    if !batch.bindings.is_empty() {
        client.wait_after_bind();
    }
    let (steps, boundaries) = plan_batch_steps(&batch.keys, keymap.shift);
    deliver(
        &cursor_id,
        target_window,
        &steps,
        &boundaries,
        client,
        StepPacing::for_text(pacing),
        batch.has_extended,
    )
}

/// Press `key` with `modifiers` held, into `target_window`, without touching
/// the core focus or the user's pointer.
pub fn send_virtual_keyboard_key(
    cursor_id: &str,
    target_window: u64,
    key: &str,
    modifiers: &[&str],
) -> Result<KeyboardDeliveryReport> {
    keyboard_key(Some(cursor_id), target_window, key, modifiers)
}

pub fn send_popup_keyboard_key(
    popup: u64,
    key: &str,
    modifiers: &[&str],
) -> Result<KeyboardDeliveryReport> {
    keyboard_key(None, popup, key, modifiers)
}

fn keyboard_key(
    session: Option<&str>,
    target_window: u64,
    key: &str,
    modifiers: &[&str],
) -> Result<KeyboardDeliveryReport> {
    let (_op, cursor_id) = session_guard(session, target_window)?;
    let mut keymap = Keymap::load()?;
    let mut guards = Vec::new();
    let mut modifier_keycodes = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let keysym = key_name_to_keysym(modifier)?;
        let (keycode, guard) =
            keycode_for_keysym(&keymap.conn, &mut keymap.mapping, keysym, modifier)?;
        guards.extend(guard);
        modifier_keycodes.push(keycode);
    }
    let keysym = key_name_to_keysym(key)?;
    let (keycode, needs_shift) = match char_to_keycode_shift(&keymap.mapping, keysym) {
        Some(found) => found,
        None => {
            let (keycode, guard) =
                keycode_for_keysym(&keymap.conn, &mut keymap.mapping, keysym, key)?;
            guards.extend(guard);
            (keycode, false)
        }
    };
    let steps = plan_chord(&modifier_keycodes, keycode, needs_shift, keymap.shift);
    let mut client = TextClient::new(&keymap.conn, Some(target_window as Window));
    client.adopt_guards(guards);
    if !client.borrowed.is_empty() {
        client.wait_after_bind();
    }
    deliver(
        &cursor_id,
        target_window,
        &steps,
        &[],
        client,
        StepPacing::keys(),
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_for_an_unowned_popup_report_the_owner_gone_before_any_keymap_work() {
        let text = send_popup_keyboard_text(90_777, "\u{1F600}x").unwrap_err();
        assert!(text.is::<PopupOwnerGone>());
        let key = send_popup_keyboard_key(90_777, "NoSuchKey", &["NoSuchModifier"]).unwrap_err();
        assert!(key.is::<PopupOwnerGone>());
    }

    /// A tiny US-like keymap: keycode 38 = a/A, 10 = 1/!, 36 = Return,
    /// 50 = Shift_L, 37 = Control_L, 64 = Alt_L, 250 = spare (NoSymbol).
    fn mapping() -> GetKeyboardMappingReply {
        let per = 2usize;
        let mut keysyms = vec![0u32; (248 - 8 + 1) * per];
        let mut set = |keycode: usize, syms: [u32; 2]| {
            let idx = (keycode - 8) * per;
            keysyms[idx..idx + per].copy_from_slice(&syms);
        };
        set(38, [0x61, 0x41]);
        set(10, [0x31, 0x21]);
        set(36, [0xff0d, 0xff0d]);
        set(50, [0xffe1, 0xffe1]);
        set(37, [0xffe3, 0xffe3]);
        set(64, [0xffe9, 0xffe9]);
        GetKeyboardMappingReply {
            keysyms_per_keycode: per as u8,
            sequence: 0,
            keysyms,
        }
    }

    fn step(evdev_code: u16, press: bool) -> KeyStep {
        KeyStep { evdev_code, press }
    }

    #[test]
    fn x_keycodes_map_to_evdev_by_subtracting_eight() {
        assert_eq!(evdev_code_for_x_keycode(38), Some(30)); // KEY_A
        assert_eq!(evdev_code_for_x_keycode(50), Some(42)); // KEY_LEFTSHIFT
        assert_eq!(evdev_code_for_x_keycode(37), Some(29)); // KEY_LEFTCTRL
        assert_eq!(evdev_code_for_x_keycode(8), Some(0));
        assert_eq!(evdev_code_for_x_keycode(7), None);
        assert_eq!(evdev_code_for_x_keycode(0), None);
        assert_eq!(step(30, true).x_keycode(), 38);
    }

    #[test]
    fn characters_resolve_to_latin1_unicode_or_named_keysyms() {
        assert_eq!(keysym_for_char('a'), 0x61);
        assert_eq!(keysym_for_char('é'), 0xe9);
        assert_eq!(keysym_for_char('€'), 0x0100_0000 | 0x20ac);
        assert_eq!(keysym_for_char('\n'), 0xff0d);
        assert_eq!(keysym_for_char('\t'), 0xff09);
    }

    #[test]
    fn text_plan_taps_keys_and_wraps_shifted_glyphs_in_shift() {
        let (steps, _) =
            plan_text_with_fallback::<()>(&mapping(), Some(50), "aA1!\n", |_, _| unreachable!())
                .unwrap();
        assert_eq!(
            steps,
            vec![
                step(30, true),
                step(30, false),
                step(42, true),
                step(30, true),
                step(30, false),
                step(42, false),
                step(2, true),
                step(2, false),
                step(42, true),
                step(2, true),
                step(2, false),
                step(42, false),
                step(28, true),
                step(28, false),
            ]
        );
    }

    #[test]
    fn a_long_text_is_confirmed_in_windows_that_fit_the_evdev_buffer() {
        let (steps, _) = plan_text_with_fallback::<()>(
            &mapping(),
            Some(50),
            &"aA1!".repeat(20),
            |_, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(characters(&steps), 80);
        let points = confirm_points(&steps);
        assert!(!points.is_empty());
        assert!(*points.last().unwrap() < steps.len() - 1);
        let mut start = 0;
        for &point in points.iter().chain([steps.len() - 1].iter()) {
            let window = &steps[start..=point];
            assert!(window.len() <= UNCONFIRMED_STEPS + 3, "{window:?}");
            let pressed = window.iter().filter(|step| step.press).count();
            assert_eq!(pressed * 2, window.len(), "{window:?}");
            start = point + 1;
        }
        assert!(confirm_points(&steps[..UNCONFIRMED_STEPS - 1]).is_empty());
    }

    #[test]
    fn text_plan_without_a_shift_keycode_types_the_unshifted_level() {
        // No Shift in the modifier map: the keycode is still tapped (the
        // server types the base glyph) rather than the character being lost.
        let (steps, _) =
            plan_text_with_fallback::<()>(&mapping(), None, "A", |_, _| unreachable!()).unwrap();
        assert_eq!(steps, vec![step(30, true), step(30, false)]);
    }

    #[test]
    fn text_plan_with_fallback_preserves_original_character_order() {
        // "a" + a char requiring remap (é, missing from this tiny keymap) +
        // "1" — a stand-in for a mixed-script string where an ASCII prefix
        // is followed by a character needing a spare-keycode remap and then
        // more ASCII. The remapped character must land in the MIDDLE of the
        // key-event sequence, not be deferred to the end.
        const REMAPPED_KEYCODE: u8 = 250; // spare, per the mapping() doc comment
        let (steps, _) = plan_text_with_fallback::<()>(&mapping(), Some(50), "aé1", |ch, _| {
            assert_eq!(
                ch, 'é',
                "only the out-of-keymap character should hit the fallback"
            );
            Ok((REMAPPED_KEYCODE, None))
        })
        .unwrap();
        let remapped_evdev = evdev_code_for_x_keycode(REMAPPED_KEYCODE).unwrap();
        assert_eq!(
            steps,
            vec![
                // 'a'
                step(30, true),
                step(30, false),
                // 'é' via the remapped spare keycode — must come BEFORE '1',
                // matching its position in the original string.
                step(remapped_evdev, true),
                step(remapped_evdev, false),
                // '1'
                step(2, true),
                step(2, false),
            ]
        );
    }

    #[test]
    fn text_plan_fails_without_steps_and_restores_remaps_when_spares_run_out() {
        let mut keymap = mapping();
        keymap
            .keysyms
            .iter_mut()
            .filter(|sym| **sym == 0)
            .skip(4)
            .for_each(|sym| *sym = 1);
        let restored = std::cell::Cell::new(0);
        let error = plan_text_with_fallback(&keymap, Some(50), "aé€a", |ch, mapping| {
            reserve_spare_keycode(mapping, keysym_for_char(ch), |_, _, _, _| {
                Ok(Restore(&restored))
            })
            .map(|(keycode, guard)| (keycode, Some(guard)))
        })
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .starts_with("typed 0 of 4 characters: the text needs 2 spare keycodes"),
            "{error:#}"
        );
        assert_eq!(restored.get(), 1);
    }

    struct Restore<'a>(&'a std::cell::Cell<usize>);

    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn text_plan_gives_distinct_missing_characters_distinct_keycodes() {
        let mut remaps = Vec::new();
        let (steps, _) = plan_text_with_fallback(&mapping(), Some(50), "é€é", |ch, mapping| {
            let (keycode, ()) =
                reserve_spare_keycode(mapping, keysym_for_char(ch), |_, _, _, _| Ok(()))?;
            remaps.push(ch);
            Ok((keycode, None::<()>))
        })
        .unwrap();
        assert_eq!(remaps, ['é', '€']);
        let presses: Vec<u16> = steps
            .iter()
            .filter(|step| step.press)
            .map(|step| step.evdev_code)
            .collect();
        assert_eq!(presses.len(), 3);
        assert_ne!(presses[0], presses[1]);
        assert_eq!(presses[0], presses[2]);
    }

    #[test]
    fn chord_plan_nests_modifiers_around_the_key_in_physical_order() {
        // ctrl+alt+a
        assert_eq!(
            plan_chord(&[37, 64], 38, false, Some(50)),
            vec![
                step(29, true),
                step(56, true),
                step(30, true),
                step(30, false),
                step(56, false),
                step(29, false),
            ]
        );
    }

    #[test]
    fn a_chord_that_repeats_a_key_sends_only_the_transitions_the_kernel_reports() {
        // ctrl+ctrl+a and ctrl+ctrl: one press and one release of Ctrl each.
        assert_eq!(
            state_changes(&plan_chord(&[37, 37], 38, false, Some(50))),
            vec![
                step(29, true),
                step(30, true),
                step(30, false),
                step(29, false)
            ]
        );
        assert_eq!(
            state_changes(&plan_chord(&[37], 37, false, Some(50))),
            vec![step(29, true), step(29, false)]
        );
        let text =
            plan_text_with_fallback::<()>(&mapping(), Some(50), "aA1!", |_, _| unreachable!())
                .unwrap()
                .0;
        assert_eq!(state_changes(&text), text);
    }

    #[test]
    fn chord_plan_adds_shift_only_when_the_key_is_shifted_and_shift_not_held() {
        // ctrl+A where 'A' is the shifted level of keycode 38: auto-Shift.
        assert_eq!(
            plan_chord(&[37], 38, true, Some(50)),
            vec![
                step(29, true),
                step(42, true),
                step(30, true),
                step(30, false),
                step(42, false),
                step(29, false),
            ]
        );
        // ctrl+shift+A: Shift already requested, never doubled.
        assert_eq!(
            plan_chord(&[37, 50], 38, true, Some(50)),
            vec![
                step(29, true),
                step(42, true),
                step(30, true),
                step(30, false),
                step(42, false),
                step(29, false),
            ]
        );
    }

    #[test]
    fn report_json_names_the_route() {
        let report = KeyboardDeliveryReport {
            virtual_focus_held: true,
            core_focus_unchanged: true,
            delivery_confirmed: false,
            key_events: 4,
            skipped_characters: vec!['€'],
            focus_guard: None,
            released_stuck: vec!["button1".into()],
            path: MPX_UINPUT_PATH,
            grab_popup: None,
        };
        let json = report.to_json();
        assert_eq!(json["path"], MPX_UINPUT_PATH);
        assert_eq!(json["key_events"], 4);
        assert_eq!(json["delivery_confirmed"], false);
        assert_eq!(json["skipped_characters"], "€");
        assert_eq!(json["released_stuck_input"][0], "button1");
        assert!(report.delivery_notes().contains("button1"));
    }

    #[test]
    fn batch_steps_for_grosse_preserve_order_and_mark_boundaries() {
        let mut keymap = mapping();
        let set = |keysyms: &mut [u32], keycode: usize, syms: [u32; 2]| {
            let idx = (keycode - 8) * 2;
            keysyms[idx..idx + 2].copy_from_slice(&syms);
        };
        set(&mut keymap.keysyms, 42, [b'g' as u32, b'G' as u32]);
        set(&mut keymap.keysyms, 27, [b'r' as u32, b'R' as u32]);
        set(&mut keymap.keysyms, 26, [b'e' as u32, b'E' as u32]);
        let batch = crate::x11_text_plan::plan_single_batch(
            "Größe",
            keymap.keysyms_per_keycode,
            &keymap.keysyms,
        )
        .unwrap();
        assert!(batch.has_extended);
        assert_eq!(batch.bindings.len(), 2);
        let oe = evdev_code_for_x_keycode(batch.bindings[0].keycode).unwrap();
        let ss = evdev_code_for_x_keycode(batch.bindings[1].keycode).unwrap();
        let (steps, boundaries) = plan_batch_steps(&batch.keys, Some(50));
        assert_eq!(
            steps,
            vec![
                step(42, true),
                step(34, true),
                step(34, false),
                step(42, false),
                step(19, true),
                step(19, false),
                step(oe, true),
                step(oe, false),
                step(ss, true),
                step(ss, false),
                step(18, true),
                step(18, false),
            ]
        );
        // Flush after 'r' release (index 5) and after 'ß' release (index 9).
        assert_eq!(boundaries, vec![5, 9]);
    }

    #[test]
    fn slave_keyboard_name_fits_the_uinput_limit_for_versioned_masters() {
        let owner = mpx_owner::Owner::current().expect("procfs identity");
        let name = slave_keyboard_name(&owner.master_name(u64::MAX));
        assert!(name.len() <= EVDEV_UINPUT_NAME_MAX_BYTES, "{name}");
        assert!(name.ends_with(UINPUT_KEYBOARD_SUFFIX));
    }

    #[test]
    fn slave_keyboard_names_from_master_pointer_name_are_unique_and_bounded() {
        let first = normalize_uinput_device_name(&slave_keyboard_name(&master_pointer_name(
            &"k".repeat(200),
        )));
        let second = normalize_uinput_device_name(&slave_keyboard_name(&master_pointer_name(
            &"k".repeat(200),
        )));
        assert_ne!(first, second);
        assert!(first.len() <= EVDEV_UINPUT_NAME_MAX_BYTES, "{first}");
        assert!(first.ends_with(UINPUT_KEYBOARD_SUFFIX), "{first}");
        assert!(second.len() <= EVDEV_UINPUT_NAME_MAX_BYTES, "{second}");
        assert!(second.ends_with(UINPUT_KEYBOARD_SUFFIX), "{second}");
    }
}
