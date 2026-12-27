// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Each session's own X pointer and keyboard: an XI2 master pair driven by
//! uinput slaves. The pool below only tracks those live devices.

use super::*;

/// XIAddMaster always creates a pointer and a keyboard together.
#[derive(Clone, Copy, Debug)]
pub(super) struct MasterPointerIds {
    pub(super) pointer_id: i32,
    pub(super) keyboard_id: i32,
}

pub(super) type Slave = ParkedSlave<VirtualDevice>;

/// A hover master has no slave. A keyboard is attached only on first use.
pub(super) struct Master {
    pub(super) ids: MasterPointerIds,
    pub(super) name: String,
    pub(super) pointer: Option<Slave>,
    pub(super) keyboard: Option<Slave>,
}

/// Xlib operations and session teardown have always had to serialize. Keep
/// the corresponding devices under that same lock, so an id cannot outlive
/// its name or refer to another session's slave.
#[derive(Default)]
pub(super) struct Mpx {
    pub(super) mode: MasterMode,
    pub(super) nonce: u64,
    pub(super) masters: HashMap<String, Master>,
    pub(super) last_use: HashMap<String, Instant>,
    pub(super) popups: HashMap<String, ClickPopups>,
    pub(super) pointers: SlavePool<VirtualDevice>,
    pub(super) keyboards: SlavePool<VirtualDevice>,
    pub(super) reaping: bool,
}

pub(super) type MpxGuard = std::sync::MutexGuard<'static, Mpx>;

pub(super) fn mpx() -> MpxGuard {
    static POOL: LazyLock<Mutex<Mpx>> = LazyLock::new(Default::default);
    POOL.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A session's master pair is released after this much inactivity;
/// `end_session` and the startup recovery cover the explicit and crash cases.
/// In pooling mode, healthy idle uinput slaves are parked in this process and
/// reused by later sessions instead of destroyed and re-hotplugged (per-session
/// churn emits uinput disconnects and XI2 hierarchy events); under
/// [`REMOVE_MASTERS_ENV`], slaves are closed before removing the master pair.
/// Pairs are pooled unless [`REMOVE_MASTERS_ENV`] is `1`; see [`Mpx::release`].
pub(super) const MPX_IDLE_TTL: Duration = Duration::from_secs(1800);

pub(super) const MPX_IDLE_REAPER_PERIOD: Duration = Duration::from_secs(60);

pub(super) const MPX_POPUP_QUIET: Duration = Duration::from_millis(250);

pub(super) const REMOVE_MASTERS_ENV: &str = "CUA_DRIVER_RS_REMOVE_MPX_MASTERS";

// evdev 0.12.2 asserts `name.len() + 1 < UINPUT_MAX_NAME_SIZE` while building
// a device. Linux defines UINPUT_MAX_NAME_SIZE as 80, leaving 78 usable bytes.
pub(super) const EVDEV_UINPUT_NAME_MAX_BYTES: usize = 78;

pub(crate) const UINPUT_UNAVAILABLE_CODE: &str = "uinput_unavailable";

#[derive(Debug, thiserror::Error)]
#[error("Linux uinput device unavailable: {reason}")]
pub(super) struct UinputUnavailable {
    pub(super) reason: String,
}

#[derive(Default)]
pub(super) struct ClickPopups {
    pub(super) windows: Vec<u64>,
    pub(super) removal_due: Option<Instant>,
}

impl Mpx {
    pub(super) fn mark_used(&mut self, cursor_id: &str) {
        self.last_use.insert(cursor_id.to_owned(), Instant::now());
        if let Some(popups) = self.popups.get_mut(cursor_id) {
            popups.removal_due = None;
        }
    }

    pub(super) fn track_click_popups(
        &mut self,
        cursor_id: &str,
        opened: impl IntoIterator<Item = u64>,
    ) {
        let opened: Vec<_> = opened.into_iter().collect();
        let tracked = &mut self.popups;
        for (id, popups) in tracked.iter_mut() {
            if id != cursor_id {
                popups.windows.retain(|window| !opened.contains(window));
            }
        }
        let windows = &mut tracked.entry(cursor_id.to_owned()).or_default().windows;
        windows.extend(opened);
        windows.sort_unstable();
        windows.dedup();
    }

    pub(super) fn popup_owner(&self, window: u64) -> Result<String> {
        self.popups
            .iter()
            .find(|(id, popups)| popups.windows.contains(&window) && self.masters.contains_key(*id))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| PopupOwnerGone.into())
    }

    pub(super) fn pointer(&mut self, cursor_id: &str) -> Result<&mut VirtualDevice> {
        self.masters
            .get_mut(cursor_id)
            .and_then(|m| m.pointer.as_mut())
            .map(|p| &mut p.device)
            .ok_or_else(|| anyhow!("missing uinput pointer for '{cursor_id}'"))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("no live session's click opened the popup")]
pub(crate) struct PopupOwnerGone;

pub(super) fn mpx_op_guard(cursor_id: &str) -> MpxGuard {
    let mut pool = mpx();
    pool.mark_used(cursor_id);
    if !pool.reaping {
        pool.reaping = std::thread::Builder::new()
            .name("cua-mpx-idle-reaper".into())
            .spawn(|| loop {
                sleep(MPX_IDLE_REAPER_PERIOD);
                let mut pool = mpx();
                for id in stale_cursor_ids(&pool.last_use, Instant::now(), MPX_IDLE_TTL) {
                    tracing::info!(cursor_id = id, "releasing idle MPX master pair");
                    pool.forget(&id);
                }
            })
            .is_ok();
    }
    pool
}

/// Sessions whose last MPX use is older than `ttl`.
pub(super) fn stale_cursor_ids(
    last_use: &HashMap<String, std::time::Instant>,
    now: std::time::Instant,
    ttl: Duration,
) -> Vec<String> {
    last_use
        .iter()
        .filter(|(_, at)| now.saturating_duration_since(**at) >= ttl)
        .map(|(id, _)| id.clone())
        .collect()
}

impl Mpx {
    pub(super) fn pooled_pointer_master_ids(
        &mut self,
        display: *mut x11::xlib::Display,
    ) -> Vec<i32> {
        if !self.mode.takes_from_pool() || self.pointers.is_empty() {
            return Vec::new();
        }
        let Ok(devices) = xi2_devices(display) else {
            return Vec::new();
        };
        self.pointers
            .live_attachments(&devices, x11::xinput2::XISlavePointer)
    }

    pub(super) fn master_pointer_name(&mut self, cursor_id: &str) -> String {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce;
        if let Ok(owner) = mpx_owner::Owner::current() {
            return owner.master_name(nonce);
        }
        // Unknown procfs identity cannot safely participate in automatic recovery.
        // Preserve ordinary operation, with the legacy name and cleanup behavior.
        let prefix = "CUA ";
        let suffix = format!(" mp-{}-{nonce}", std::process::id());
        let max_cursor_bytes = EVDEV_UINPUT_NAME_MAX_BYTES.saturating_sub(
            prefix.len() + suffix.len() + x11_mpx_pool::MAX_UINPUT_SLAVE_SUFFIX_LEN,
        );
        let cursor_id = sanitize_device_name(cursor_id);
        format!(
            "{prefix}{}{suffix}",
            truncate_utf8(&cursor_id, max_cursor_bytes)
        )
    }
}

pub(super) fn slave_pointer_name(master_name: &str) -> String {
    format!("{master_name}{UINPUT_POINTER_SUFFIX}")
}

pub(super) fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

pub(super) fn sanitize_device_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect()
}

pub(super) fn normalize_uinput_device_name(name: &str) -> String {
    let sanitized = sanitize_device_name(name);
    truncate_utf8(&sanitized, EVDEV_UINPUT_NAME_MAX_BYTES).to_owned()
}

pub(super) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

pub(crate) fn uinput_unavailable(reason: impl Into<String>) -> anyhow::Error {
    UinputUnavailable {
        reason: reason.into(),
    }
    .into()
}

pub(super) fn guarded_uinput_creation<T>(
    name: &str,
    create: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    let name = normalize_uinput_device_name(name);
    match catch_unwind(AssertUnwindSafe(|| create(&name))) {
        Ok(Ok(device)) => Ok(device),
        Ok(Err(error)) => Err(uinput_unavailable(error.to_string())),
        Err(payload) => Err(uinput_unavailable(format!(
            "device creation panicked: {}",
            panic_payload_message(payload.as_ref())
        ))),
    }
}

pub(crate) fn is_uinput_unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UinputUnavailable>().is_some()
}

pub(super) fn master_pointer_device_name(master_name: &str) -> String {
    format!("{master_name} pointer")
}

pub(super) fn supports_parallel_pointer_injection(display: *mut x11::xlib::Display) -> Result<()> {
    let vendor = x_server_vendor(display);
    if vendor.to_ascii_lowercase().contains("tigervnc") {
        bail!(
            "parallel_mouse_drag is not supported on this X server ('{vendor}'). \
             Xtigervnc exposes only its built-in VNC/XTEST devices, so Linux uinput/libinput \
             pointers cannot become real X input devices here."
        );
    }
    if x_server_exe_name().as_deref() == Some("Xtigervnc") {
        let display_name = std::env::var("DISPLAY").unwrap_or_else(|_| "<unknown>".to_owned());
        bail!(
            "parallel_mouse_drag is not supported on display {display_name} because the active X server is Xtigervnc. \
             Xtigervnc exposes only its built-in VNC/XTEST devices, so Linux uinput/libinput pointers \
             cannot become real X input devices in this environment."
        );
    }
    Ok(())
}

pub(crate) fn check_parallel_pointer_support() -> Result<()> {
    with_display(supports_parallel_pointer_injection)
}

pub(super) fn with_display<T>(run: impl FnOnce(*mut x11::xlib::Display) -> Result<T>) -> Result<T> {
    let display = open_display()?;
    run(display.0)
}

pub(super) fn with_virtual_pointer<T>(
    run: impl FnOnce(*mut x11::xlib::Display) -> Result<T>,
) -> Result<T> {
    with_display(|display| {
        supports_parallel_pointer_injection(display)?;
        run(display)
    })
}

/// The file name of the X server binary backing `DISPLAY`, read from the PID in
/// the server's standard `/tmp/.X{N}-lock` file. Used to recognise servers that
/// can't expose uinput/libinput pointers as real X input slaves.
pub(super) fn x_server_exe_name() -> Option<String> {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let display_num = display
        .rsplit(':')
        .next()?
        .split('.')
        .next()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let lock_path = format!("/tmp/.X{display_num}-lock");
    let pid = fs::read_to_string(lock_path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
            return Some(name.to_owned());
        }
    }
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// True when `DISPLAY` is served by a headless Xvfb. Xvfb has no udev/libinput
/// hotplug, so a uinput device never becomes an X input slave — the whole MPX
/// real-input path (master pointer + uinput slave + shield grab) can never
/// work, and `Mpx::ensure_master` would otherwise burn the 5 s slave-bind
/// timeout per attempt before failing.
pub(super) fn is_xvfb_process_running() -> bool {
    x_server_exe_name().as_deref() == Some("Xvfb")
}

pub(crate) fn uinput_accessible() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

pub fn real_pointer_input_available() -> bool {
    // KDE Plasma 6 / Qt 6.11 applications on X11 can crash session-wide when
    // an ephemeral uinput pointer is hotplugged into Xorg. Foreground input
    // does not need that device: XTEST after activation still works. Do not
    // even probe /dev/uinput there. Creating the device is itself the
    // dangerous operation; a later fallback is too late once Xorg has
    // announced the hotplug to Qt clients.
    if crate::desktop::kde_x11() {
        return false;
    }

    // `Mpx::ensure_master` creates an XI2 master before attaching the
    // uinput slave. If this process cannot open /dev/uinput, attempting that
    // path on every click/scroll would create and abandon an XInput master
    // pair until Xorg terminates the client with BadAlloc. Skip MPX entirely
    // when the required device is inaccessible.
    if !uinput_accessible() {
        return false;
    }
    check_parallel_pointer_support().is_ok() && !is_xvfb_process_running()
}

pub(super) fn reject_unsafe_hotplug_session(
    unsafe_hotplug_session: bool,
    recovery: &str,
) -> Result<()> {
    if let Some(reason) = x11_mpx_pool::unsafe_hotplug_refusal(unsafe_hotplug_session, recovery) {
        return Err(uinput_unavailable(reason));
    }
    Ok(())
}

impl Mpx {
    pub(super) fn ensure_master(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
        unsafe_hotplug_session: bool,
    ) -> Result<MasterPointerIds> {
        reject_unsafe_hotplug_session(
            unsafe_hotplug_session,
            "retry with delivery_mode='foreground'",
        )?;
        if let Some(master) = self.masters.get(cursor_id) {
            return Ok(master.ids);
        }
        self.take_master_pair(req, display, cursor_id)
    }

    pub(super) fn pointer_for(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
    ) -> Result<(MasterPointerIds, &mut VirtualDevice)> {
        let ids = self.ensure_master(req, display, cursor_id, crate::desktop::kde_x11())?;
        Ok((ids, self.pointer(cursor_id)?))
    }
}

pub(super) fn plug_fresh_uinput_pointer(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    base: &str,
) -> Result<Slave> {
    let device_name = normalize_uinput_device_name(&slave_pointer_name(base));
    let device = create_uinput_pointer(&device_name)?;
    let slave_id = wait_for_slave_id(
        req,
        display,
        &device_name,
        x11::xinput2::XISlavePointer,
        Duration::from_secs(5),
    )?;
    Ok(Slave {
        device,
        slave_id,
        device_name,
    })
}

impl Mpx {
    pub(super) fn acquire_pointer_for_claimed_pair(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        base: &str,
        pair: &ClaimedPair,
    ) -> Result<(Slave, bool)> {
        let devices = xi2_devices(display)?;
        let reused =
            self.pointers
                .take_matching(&devices, x11::xinput2::XISlavePointer, pair.pointer_id);
        if let Some((parked, attachment)) = reused {
            if x11_mpx_pool::needs_reattach(attachment, pair.pointer_id) {
                attach_slave_to_master(display, parked.slave_id, pair.pointer_id)?;
                set_flat_pointer_accel(display, parked.slave_id);
            }
            return Ok((parked, true));
        }
        // Every parked pointer vanished between the pre-claim scan and claim.
        let pointer = plug_fresh_uinput_pointer(req, display, base)?;
        attach_slave_to_master(display, pointer.slave_id, pair.pointer_id)?;
        set_flat_pointer_accel(display, pointer.slave_id);
        Ok((pointer, false))
    }

    /// Reuse a parked uinput pointer when one is still live in pooling mode (or
    /// plug a fresh one in first on a server with no parked pointer), take a master
    /// pair (from the pool unless [`REMOVE_MASTERS_ENV`] is `1`, else a fresh one),
    /// and attach the pointer when it is not already attached to that master.
    pub(super) fn take_master_pair(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
    ) -> Result<MasterPointerIds> {
        require_xi2(display)?;

        let mode = self.mode;
        let base = self.master_pointer_name(cursor_id);
        let live_attachments = self.pooled_pointer_master_ids(display);
        let (pair, pointer, reused_slave) = if !live_attachments.is_empty() {
            // A live parked uinput pointer already proves this X server hotplugs
            // uinput devices. Prefer a claimable master pair it is already attached
            // to so reuse emits no XIChangeHierarchy request at all.
            let pair = MasterEvents::Core.take(
                mode,
                display,
                &base,
                PairPreference::Prefer(&live_attachments),
            )?;
            match self.acquire_pointer_for_claimed_pair(req, display, &base, &pair) {
                Ok((pointer, reused_slave)) => (pair, pointer, reused_slave),
                Err(error) => {
                    mode.release_pair(display, pair.pointer_id, &pair.pointer_name);
                    return Err(error);
                }
            }
        } else {
            // The uinput slave must show up as an X device before any master pair
            // is taken or added. A server without uinput hotplug (no udev/libinput)
            // then fails here with its hierarchy untouched, and never gains a pair
            // that could only be removed again.
            let pointer = plug_fresh_uinput_pointer(req, display, &base)?;
            let pair = MasterEvents::Core.take(mode, display, &base, PairPreference::Any)?;
            if let Err(error) = attach_slave_to_master(display, pointer.slave_id, pair.pointer_id) {
                mode.release_pair(display, pair.pointer_id, &pair.pointer_name);
                return Err(error);
            }
            set_flat_pointer_accel(display, pointer.slave_id);
            (pair, pointer, false)
        };
        tracing::debug!(
            cursor_id,
            pointer_id = pair.pointer_id,
            added = pair.added,
            reused_slave,
            "took MPX master pair"
        );

        Ok(self.attach(cursor_id, pair, Some(pointer)))
    }

    pub(super) fn attach(
        &mut self,
        cursor_id: &str,
        pair: ClaimedPair,
        pointer: Option<Slave>,
    ) -> MasterPointerIds {
        let ids = MasterPointerIds {
            pointer_id: pair.pointer_id,
            keyboard_id: pair.keyboard_id,
        };
        self.masters.insert(
            cursor_id.to_owned(),
            Master {
                ids,
                name: pair.pointer_name,
                pointer,
                keyboard: None,
            },
        );
        ids
    }

    pub(super) fn forget(&mut self, cursor_id: &str) {
        if !cursor_id.ends_with(":hover") {
            self.forget(&hover::hover_key(cursor_id));
        }
        match self.popups.get_mut(cursor_id) {
            Some(popups) if popups.removal_due.is_some() => {}
            Some(popups) if !popups.windows.is_empty() => {
                let remove_by = self
                    .last_use
                    .get(cursor_id)
                    .copied()
                    .unwrap_or_else(Instant::now)
                    + MPX_IDLE_TTL;
                match spawn_popup_waiter(cursor_id.to_owned(), remove_by) {
                    Ok(_) => {
                        popups.removal_due = Some(remove_by);
                        self.last_use.remove(cursor_id);
                    }
                    Err(error) => tracing::warn!(cursor_id, %error, "MPX popup waiter not started"),
                }
            }
            _ => self.release(cursor_id),
        }
    }
}

pub fn forget_master_pointer(cursor_id: &str) {
    mpx().forget(cursor_id);
}

pub(super) fn popups_mapped(windows: &[u64]) -> Option<bool> {
    let (conn, _) = RustConnection::connect(None).ok()?;
    let mut mapped = false;
    for &window in windows {
        match conn.get_window_attributes(window as Window).ok()?.reply() {
            Ok(attrs) => mapped |= attrs.map_state == MapState::VIEWABLE,
            Err(x11rb::errors::ReplyError::X11Error(_)) => {}
            Err(_) => return None,
        }
    }
    Some(mapped)
}

pub(super) fn popup_wait_over(
    mapped: Option<bool>,
    quiet: &mut Option<Instant>,
    remove_by: Instant,
) -> bool {
    let now = Instant::now();
    *quiet = (mapped == Some(false)).then(|| quiet.unwrap_or(now));
    quiet.is_some_and(|since| now - since >= MPX_POPUP_QUIET) || now >= remove_by
}

pub(super) fn spawn_popup_waiter(cursor_id: String, remove_by: Instant) -> Result<()> {
    std::thread::Builder::new()
        .name("cua-mpx-popup-wait".into())
        .spawn(move || {
            let mut quiet = None;
            loop {
                sleep(Duration::from_millis(100));
                let mut pool = mpx();
                let Some(popups) = pool.popups.get(&cursor_id) else {
                    return;
                };
                if popups.removal_due != Some(remove_by) {
                    return;
                }
                if popup_wait_over(popups_mapped(&popups.windows), &mut quiet, remove_by) {
                    return pool.release(&cursor_id);
                }
            }
        })?;
    Ok(())
}

impl Mpx {
    /// Release the session's master pair.
    ///
    /// In pooling mode (default), healthy idle uinput slaves whose master is still
    /// live are parked inside this process for reuse by later sessions (closed once
    /// when the process exits, avoiding kernel uinput disconnect/hotplug and XI2
    /// hierarchy churn on every session end or idle expiry); slaves with stuck
    /// buttons/modifiers or a vanished master are closed immediately so the kernel
    /// clears them. The master pair itself is parked and its holder mark cleared.
    ///
    /// Unless [`REMOVE_MASTERS_ENV`] is `1`, never `XIRemoveMaster`: every Qt 6.5+
    /// client on the display segfaults when any master device is removed
    /// (QTBUG-146876, trycua/cua#7325), and mutter 42.x crashes on the hierarchy
    /// churn. Under [`REMOVE_MASTERS_ENV`], the uinput slaves are closed before
    /// removing the pair so Xorg does not return them to the virtual core devices.
    pub(super) fn release(&mut self, cursor_id: &str) {
        self.last_use.remove(cursor_id);
        self.popups.remove(cursor_id);
        let Some(Master {
            ids,
            name: pointer_name,
            pointer,
            keyboard,
        }) = self.masters.remove(cursor_id)
        else {
            return;
        };
        let Ok(display) = open_display() else {
            return;
        };
        let display = display.0;
        let mode = self.mode;
        let (mut parked_pointer, mut parked_keyboard) = (false, false);
        if mode.takes_from_pool() && (pointer.is_some() || keyboard.is_some()) {
            let state = master_input(display, ids.pointer_id);
            let master_live = state.is_some();
            let pointer_idle = state.as_ref().is_some_and(|state| state.buttons == 0);
            let keyboard_idle = state.as_ref().is_some_and(|state| state.mods.base == 0);
            if let Some(pointer) = pointer
                .filter(|_| x11_mpx_pool::should_park_uinput(true, master_live, pointer_idle))
            {
                self.pointers.push(pointer);
                parked_pointer = true;
            }
            if let Some(keyboard) = keyboard
                .filter(|_| x11_mpx_pool::should_park_uinput(true, master_live, keyboard_idle))
            {
                self.keyboards.push(keyboard);
                parked_keyboard = true;
            }
        } else {
            drop(pointer);
            drop(keyboard);
        }
        mode.release_pair(display, ids.pointer_id, &pointer_name);
        tracing::debug!(
            cursor_id,
            pointer_id = ids.pointer_id,
            parked_pointer,
            parked_keyboard,
            "released MPX master pair"
        );
    }
}

/// Device property on a pooled master pointer naming the process that holds
/// the pair ([`mpx_owner::Owner::holder_token`]); empty when the pair is free.
pub(super) const MPX_HOLDER_PROPERTY: &std::ffi::CStr = c"_CUA_MPX_HOLDER";

/// Holder mark of a process whose identity procfs cannot prove. Nobody can
/// tell whether it is gone, so only that process frees the pair again.
pub(super) const UNVERIFIABLE_HOLDER: &[u8] = b"?";

/// Who holds a pooled master pair, read from its holder mark (or, with no
/// mark, from the creator encoded in the master's name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PairHolder {
    Free,
    Owner(mpx_owner::Owner),
    /// Not a Cua pair, or a holder nobody can verify: never touched.
    Unknown,
}

pub(super) fn pair_holder(mark: Option<&[u8]>, pointer_name: &str) -> PairHolder {
    let owner = match mark {
        Some([]) => return PairHolder::Free,
        Some(token) => mpx_owner::Owner::from_holder_token(token),
        // A pair just added (or added by a driver from before the pool) has no
        // mark yet; its creator, encoded atomically in the name, holds it.
        None => mpx_owner::Owner::from_pointer_name(pointer_name),
    };
    owner.map_or(PairHolder::Unknown, PairHolder::Owner)
}

/// A pair can be taken when it is free or its holder is provably gone.
pub(super) fn pair_claimable(
    holder: &PairHolder,
    gone: impl Fn(&mpx_owner::Owner) -> bool,
) -> bool {
    match holder {
        PairHolder::Free => true,
        PairHolder::Owner(owner) => gone(owner),
        PairHolder::Unknown => false,
    }
}

#[derive(Clone, Debug)]
pub(super) struct ClaimedPair {
    pub(super) pointer_id: i32,
    pub(super) keyboard_id: i32,
    pub(super) pointer_name: String,
    pub(super) added: bool,
}

pub(super) fn holder_atom(display: *mut x11::xlib::Display) -> x11::xlib::Atom {
    unsafe { x11::xlib::XInternAtom(display, MPX_HOLDER_PROPERTY.as_ptr(), x11::xlib::False) }
}

/// The holder mark on `pointer_id`, or `None` when it has none.
pub(super) fn read_holder_mark(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
    atom: x11::xlib::Atom,
) -> Option<Vec<u8>> {
    let (kind, mark) = xi_byte_property(display, pointer_id, atom)?;
    (kind == x11::xlib::XA_STRING).then_some(mark)
}

pub(super) fn write_holder_mark(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
    atom: x11::xlib::Atom,
    mark: &[u8],
) {
    write_xi_byte_property(display, pointer_id, atom, x11::xlib::XA_STRING, mark);
}

/// This process's holder mark.
pub(super) fn own_holder_mark(owner: Option<&mpx_owner::Owner>) -> Vec<u8> {
    owner.map_or_else(
        || UNVERIFIABLE_HOLDER.to_vec(),
        |owner| owner.holder_token().into_bytes(),
    )
}

/// Run `f` under `XGrabServer`, so no other client (another driver process
/// included) changes the hierarchy or a holder mark between our read and
/// write. A panic under the grab would freeze the whole desktop until this
/// process dies, so it is caught and the grab always released. Pass the
/// grabbed connection down to removal instead of acquiring a nested grab.
pub(super) fn with_server_grabbed<T>(
    display: *mut x11::xlib::Display,
    f: impl FnOnce(&ServerGrab) -> Result<T>,
) -> Result<T> {
    unsafe { x11::xlib::XGrabServer(display) };
    let result = catch_unwind(AssertUnwindSafe(|| f(&ServerGrab(display))));
    match result {
        Ok(result) => result,
        Err(payload) => Err(anyhow!(
            "MPX pool operation panicked (server grab released): {}",
            panic_payload_message(payload.as_ref())
        )),
    }
}

/// XIAddMaster's send_core is fixed for the lifetime of a master. A core
/// button event would trip click-to-focus grabs even on a later pool reuse.
/// Keep XI-only pairs out of the core pool (including older driver processes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MasterEvents {
    Core,
    XiOnly,
}

impl MasterEvents {
    pub(super) fn prefix(self) -> &'static str {
        match self {
            Self::Core => "CUA ",
            Self::XiOnly => "CUA-XI2 ",
        }
    }

    pub(super) fn take(
        self,
        mode: MasterMode,
        display: *mut x11::xlib::Display,
        base: &str,
        preference: PairPreference<'_>,
    ) -> Result<ClaimedPair> {
        let base = base.replacen(Self::Core.prefix(), self.prefix(), 1);
        if mode.takes_from_pool() {
            claim_master_pair(display, &base, self, preference)
        } else {
            add_master_pair(display, &base, self)
        }
    }
}

/// Take a free master pair (or one whose holder is provably gone) and mark it
/// as ours; add a new pair named `base` only when none can be taken.
pub(super) fn claim_master_pair(
    display: *mut x11::xlib::Display,
    base: &str,
    events: MasterEvents,
    preference: PairPreference<'_>,
) -> Result<ClaimedPair> {
    let current = mpx_owner::Owner::current().ok();
    let mark = own_holder_mark(current.as_ref());
    let atom = holder_atom(display);
    if atom == 0 {
        bail!("could not intern {MPX_HOLDER_PROPERTY:?}");
    }
    with_server_grabbed(display, |_| {
        let mut claimable = Vec::new();
        for master in xi2_master_pointers(display)? {
            let (pointer_id, keyboard_id, name) =
                (master.device_id, master.attachment, master.name);
            if !name.starts_with(events.prefix()) {
                continue;
            }
            let holder = pair_holder(
                read_holder_mark(display, pointer_id, atom).as_deref(),
                &name,
            );
            let gone = |owner: &mpx_owner::Owner| {
                current
                    .as_ref()
                    .is_some_and(|current| owner.stale_in(current))
            };
            if pair_claimable(&holder, gone) {
                claimable.push((pointer_id, keyboard_id, name));
            }
        }
        let claimable_ids: Vec<i32> = claimable.iter().map(|(id, _, _)| *id).collect();
        if let Some(index) = x11_mpx_pool::pick_claimable_pair(&claimable_ids, preference) {
            let (pointer_id, keyboard_id, pointer_name) = claimable.swap_remove(index);
            write_holder_mark(display, pointer_id, atom, &mark);
            return Ok(ClaimedPair {
                pointer_id,
                keyboard_id,
                pointer_name,
                added: false,
            });
        }

        let pair = add_master_pair(display, base, events)?;
        write_holder_mark(display, pair.pointer_id, atom, &mark);
        Ok(pair)
    })
}

pub(super) fn add_master_pair(
    display: *mut x11::xlib::Display,
    base: &str,
    events: MasterEvents,
) -> Result<ClaimedPair> {
    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    let name = CString::new(base)?;
    unsafe {
        let add = change.add();
        (*add)._type = x11::xinput2::XIAddMaster;
        (*add).name = name.as_ptr() as *mut _;
        // The uinput and hover paths also serve core-only clients.
        (*add).send_core = i32::from(events == MasterEvents::Core);
        (*add).enable = 1;
    }
    let rc = unsafe { x11::xinput2::XIChangeHierarchy(display, &mut change, 1) };
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIAddMaster) failed with status {rc}");
    }
    let pointer_name = master_pointer_device_name(base);
    let master = xi2_master_pointers(display)?
        .into_iter()
        .find(|master| master.name == pointer_name)
        .ok_or_else(|| anyhow!("failed to locate created master pointer '{pointer_name}'"))?;
    Ok(ClaimedPair {
        pointer_id: master.device_id,
        keyboard_id: master.attachment,
        pointer_name,
        added: true,
    })
}

/// Park a pair's cursor in the bottom-right corner of the screen and mark the
/// pair free. Any healthy uinput slaves are already parked or closed.
pub(super) fn free_master_pair(display: *mut x11::xlib::Display, pointer_id: i32) {
    ignoring_x_errors(display, || unsafe {
        let screen = x11::xlib::XDefaultScreen(display);
        warp_device(
            display,
            pointer_id,
            (x11::xlib::XDisplayWidth(display, screen) - 1).max(0),
            (x11::xlib::XDisplayHeight(display, screen) - 1).max(0),
        )
    });
    let atom = holder_atom(display);
    if atom != 0 {
        write_holder_mark(display, pointer_id, atom, b"");
    }
}

/// Startup recovery: return pairs whose holder is provably gone (a driver
/// that was killed) to the pool, parking their cursors, or with [`REMOVE_MASTERS_ENV`] remove them.
/// A PID alone cannot identify a holder on a shared/remote X server or across
/// restarts, so only versioned, same-domain holders are considered.
pub(crate) fn release_orphaned_master_pairs() {
    if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        return;
    }
    let Ok(owner) = mpx_owner::Owner::current() else {
        return;
    };
    let pool = mpx();
    let Ok(display) = open_display() else {
        return;
    };
    let display = display.0;
    let atom = holder_atom(display);
    let mode = pool.mode;
    // No network or arbitrary filesystem reads occur under this grab: holder
    // checks inspect local procfs and kill(pid, 0).
    let result = with_server_grabbed(display, |grab| {
        for master in xi2_master_pointers(display)? {
            let (pointer_id, name) = (master.device_id, master.name);
            if !name.starts_with(MasterEvents::Core.prefix())
                && !name.starts_with(MasterEvents::XiOnly.prefix())
            {
                continue;
            }
            let holder = pair_holder(
                read_holder_mark(display, pointer_id, atom).as_deref(),
                &name,
            );
            let creator_gone = || {
                mpx_owner::Owner::from_pointer_name(&name)
                    .is_some_and(|creator| creator.stale_in(&owner))
            };
            if mode.reaps(&holder, |holder| holder.stale_in(&owner), creator_gone) {
                if let Err(error) = mode.retire(grab, pointer_id, &name) {
                    tracing::warn!(pointer_id, %error, "MPX master pair not removed");
                    continue;
                }
                match mode {
                    MasterMode::Pool => tracing::info!(
                        device_id = pointer_id,
                        "returned orphaned Cua MPX master pair to the pool"
                    ),
                    MasterMode::Remove => tracing::info!(
                        device_id = pointer_id,
                        "removed orphaned Cua MPX master pair"
                    ),
                }
            }
        }
        Ok(())
    });
    if let Err(error) = result {
        tracing::warn!("MPX orphan recovery incomplete: {error}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MasterMode {
    Pool,
    Remove,
}

impl Default for MasterMode {
    fn default() -> Self {
        Self::from_env(std::env::var(REMOVE_MASTERS_ENV).ok().as_deref())
    }
}

impl MasterMode {
    pub(super) fn from_env(value: Option<&str>) -> Self {
        if value == Some("1") {
            Self::Remove
        } else {
            Self::Pool
        }
    }

    pub(super) fn takes_from_pool(self) -> bool {
        self == Self::Pool
    }

    pub(super) fn removes_on_release(self) -> bool {
        self == Self::Remove
    }

    pub(super) fn reaps(
        self,
        holder: &PairHolder,
        gone: impl Fn(&mpx_owner::Owner) -> bool,
        creator_gone: impl FnOnce() -> bool,
    ) -> bool {
        match (self, holder) {
            (_, PairHolder::Owner(owner)) => gone(owner),
            (Self::Remove, PairHolder::Free) => creator_gone(),
            _ => false,
        }
    }

    pub(super) fn release_pair(
        self,
        display: *mut x11::xlib::Display,
        pointer_id: i32,
        pointer_name: &str,
    ) {
        if self.removes_on_release() {
            if let Err(error) =
                with_server_grabbed(display, |grab| self.retire(grab, pointer_id, pointer_name))
            {
                tracing::warn!(pointer_id, %error, "MPX master pair not removed");
            }
        } else {
            free_master_pair(display, pointer_id);
        }
    }

    pub(super) fn retire(
        self,
        grab: &ServerGrab,
        pointer_id: i32,
        pointer_name: &str,
    ) -> Result<()> {
        match self {
            Self::Remove => remove_master_pointer(grab, pointer_id, pointer_name),
            Self::Pool => {
                free_master_pair(grab.0, pointer_id);
                Ok(())
            }
        }
    }
}

pub(super) struct ServerGrab(pub(super) *mut x11::xlib::Display);

impl Drop for ServerGrab {
    fn drop(&mut self) {
        unsafe {
            x11::xlib::XUngrabServer(self.0);
            x11::xlib::XSync(self.0, 0);
        }
    }
}

// Check the device name under the grab in case the server reused the id.
// Confirm removal by readback with Xlib's process-exiting handler disabled.
pub(super) fn remove_master_pointer(
    grab: &ServerGrab,
    pointer_id: i32,
    pointer_name: &str,
) -> Result<()> {
    let display = grab.0;
    let present = || -> Result<bool> {
        Ok(xi2_master_pointers(display)?
            .iter()
            .any(|master| master.device_id == pointer_id && master.name == pointer_name))
    };
    if !present()? {
        bail!("master pointer {pointer_id} is no longer {pointer_name:?}");
    }
    let devices = xi2_devices(display)?;
    let core = |name: &str, use_| {
        let mut found = devices.iter().filter(|d| d.name == name && d.use_ == use_);
        found.next().map(|device| device.device_id)
    };
    let return_pointer = core("Virtual core pointer", x11::xinput2::XIMasterPointer);
    let return_keyboard = core("Virtual core keyboard", x11::xinput2::XIMasterKeyboard);
    let (Some(return_pointer), Some(return_keyboard)) = (return_pointer, return_keyboard) else {
        bail!("cannot remove MPX master without its virtual core return devices");
    };

    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    let rc = unsafe {
        let remove = change.remove();
        (*remove)._type = x11::xinput2::XIRemoveMaster;
        (*remove).deviceid = pointer_id;
        (*remove).return_mode = x11::xinput2::XIAttachToMaster;
        (*remove).return_pointer = return_pointer;
        (*remove).return_keyboard = return_keyboard;
        ignoring_x_errors(display, || {
            x11::xinput2::XIChangeHierarchy(display, &mut change, 1)
        })
    };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIRemoveMaster) failed with status {rc}");
    }
    if present()? {
        bail!("XIRemoveMaster left master pointer {pointer_id} in place");
    }
    Ok(())
}

pub(super) fn create_uinput_pointer(name: &str) -> Result<VirtualDevice> {
    guarded_uinput_creation(name, |name| {
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_RIGHT);
        keys.insert(Key::BTN_MIDDLE);

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_X);
        rel_axes.insert(RelativeAxisType::REL_Y);
        // REL_WHEEL (vertical) and REL_HWHEEL (horizontal) so the same uinput
        // slave can also drive scroll: libinput turns these into the XI2
        // smooth-scroll events GTK consumes, where synthetic Button4-7
        // XSendEvents are dropped.
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        Ok(evdev::uinput::VirtualDeviceBuilder::new()?
            .name(name)
            .with_keys(&keys)?
            .with_relative_axes(&rel_axes)?
            .build()?)
    })
}

/// Modifier evdev codes the virtual keyboard may hold mid-chord.
pub(super) const MODIFIER_EVDEV_CODES: [u16; 8] = [42, 54, 29, 97, 56, 100, 125, 126];

#[derive(Default)]
pub(super) struct MasterInput {
    pub(super) position: (i32, i32),
    pub(super) buttons: u8,
    pub(super) mods: x11::xinput2::XIModifierState,
}

/// A disappeared master cannot be used or returned to the device pool.
pub(super) fn master_input(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
) -> Option<MasterInput> {
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let mut root_ret = 0;
    let mut child_ret = 0;
    let (mut rx, mut ry, mut wx, mut wy) = (0f64, 0f64, 0f64, 0f64);
    let mut buttons = x11::xinput2::XIButtonState::default();
    let mut mods = x11::xinput2::XIModifierState::default();
    let mut group = x11::xinput2::XIModifierState::default();
    let rc = ignoring_x_errors(display, || unsafe {
        x11::xinput2::XIQueryPointer(
            display,
            pointer_id,
            root,
            &mut root_ret,
            &mut child_ret,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut buttons,
            &mut mods,
            &mut group,
        )
    });
    // XI's first byte holds the three buttons we can synthesize.
    let held = if buttons.mask_len > 0 && !buttons.mask.is_null() {
        (unsafe { *buttons.mask }) & 0b1110
    } else {
        0
    };
    if !buttons.mask.is_null() {
        unsafe { x11::xlib::XFree(buttons.mask.cast()) };
    }
    (rc != 0).then(|| MasterInput {
        position: (rx.round() as i32, ry.round() as i32),
        buttons: held,
        mods,
    })
}

/// Release anything the session's virtual master still holds from an earlier
/// aborted action: pointer buttons (a shield replay that timed out returned
/// before the release) and keyboard modifiers (a chord interrupted mid-way).
///
/// A held button is not cosmetic: every key event from the paired virtual
/// keyboard then carries `Button1Mask` (bit 8) in its core `state`, which
/// at-spi2 forwards verbatim and Orca reads as its `ORCA_MODIFIER_MASK`
/// (`1 << 8`) — a plain space becomes "Orca+space" and opens the Screen
/// Reader Preferences. Returns what was released, for the tool's report.
pub(super) fn release_stuck_virtual_input(
    cursor_id: &str,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    pointer: Option<&mut Slave>,
    keyboard: &mut VirtualDevice,
) -> Vec<String> {
    let mut released = Vec::new();
    let MasterInput { buttons, mods, .. } =
        master_input(display, ids.pointer_id).unwrap_or_default();
    if buttons != 0 {
        if let Some(pointer) = pointer {
            for button in (1u8..=3).filter(|button| buttons & (1 << button) != 0) {
                if emit_button(Request::default(), &mut pointer.device, button, false).is_ok() {
                    released.push(format!("button{button}"));
                }
            }
        }
    }
    if mods.base != 0 {
        let mut any = false;
        for code in MODIFIER_EVDEV_CODES {
            any |= keyboard
                .emit(&[InputEvent::new(EventType::KEY, code, 0)])
                .is_ok();
        }
        if any {
            released.push(format!("modifiers(base=0x{:x})", mods.base));
        }
    }
    if mods.locked != 0 || mods.latched != 0 {
        // A locked/latched modifier on the virtual master (CapsLock leaked
        // from an interrupted chord) would shift every later character.
        ignoring_x_errors(display, || unsafe {
            x11::xlib::XkbLockModifiers(display, ids.keyboard_id as u32, 0xff, 0);
            x11::xlib::XkbLatchModifiers(display, ids.keyboard_id as u32, 0xff, 0)
        });
        released.push(format!(
            "locked/latched modifiers (0x{:x}/0x{:x})",
            mods.locked, mods.latched
        ));
    }
    if !released.is_empty() {
        unsafe { x11::xlib::XSync(display, 0) };
        tracing::warn!(cursor_id, ?released, "released stuck virtual input state");
        sleep(Duration::from_millis(20));
    }
    released
}

#[cfg(test)]
mod path_tests {
    use super::{
        along_path, click_event_target, create_uinput_pointer, guarded_uinput_creation,
        is_uinput_unavailable, modifiers_to_state, mpx_op_guard, normalize_uinput_device_name,
        sample_function, slave_pointer_name, EVDEV_UINPUT_NAME_MAX_BYTES, UINPUT_POINTER_SUFFIX,
    };
    use x11rb::protocol::xproto::{EventMask, KeyButMask};

    /// Regression for the `XSetErrorHandler` swap race: every caller that
    /// could swap the process-global X11 error handler while an MPX
    /// operation is mid-swap must take the MPX operation lock first. This
    /// doesn't touch X11 (no display in CI), but proves the lock itself is
    /// exclusive and not reentrant-by-accident: a second `mpx_op_guard` call
    /// blocks until the first is dropped, exactly the property the handler
    /// swap needs to be race-free.
    #[test]
    fn mpx_op_guard_is_mutually_exclusive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let entered_second = Arc::new(AtomicBool::new(false));
        let first = mpx_op_guard("test-a");
        let entered_second_clone = entered_second.clone();
        let handle = std::thread::spawn(move || {
            let _second = mpx_op_guard("test-b");
            entered_second_clone.store(true, Ordering::SeqCst);
        });
        // The second guard cannot have been acquired yet — it is blocked on
        // the lock we are still holding.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !entered_second.load(Ordering::SeqCst),
            "second guard acquired while the first was still held"
        );
        drop(first);
        handle.join().unwrap();
        assert!(entered_second.load(Ordering::SeqCst));
    }

    #[test]
    fn synthetic_click_keeps_release_on_press_recipient() {
        let path = [
            (
                10,
                394,
                220,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (11, 24, 30, EventMask::BUTTON_PRESS),
            (12, 6, 8, EventMask::BUTTON_RELEASE),
        ];

        assert_eq!(click_event_target(&path), (11, 24, 30));
    }

    #[test]
    fn synthetic_click_uses_deepest_common_target_for_both_events() {
        let path = [
            (
                10,
                394,
                220,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (
                11,
                24,
                30,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (12, 6, 8, EventMask::NO_EVENT),
        ];

        assert_eq!(click_event_target(&path), (11, 24, 30));
    }

    #[test]
    fn synthetic_click_preserves_recipient_local_coordinates_and_event_fallback() {
        let path = [
            (10, 394, 220, EventMask::BUTTON_PRESS),
            (11, 24, 30, EventMask::NO_EVENT),
            (12, 6, 8, EventMask::NO_EVENT),
        ];

        assert_eq!(click_event_target(&path), (10, 394, 220));
    }

    #[test]
    fn click_modifier_state_combines_canonical_names_and_aliases() {
        let state = modifiers_to_state(&["ctrl", "shift", "meta"]);
        assert!(state.contains(KeyButMask::CONTROL));
        assert!(state.contains(KeyButMask::SHIFT));
        assert!(state.contains(KeyButMask::MOD4));
        assert!(!state.contains(KeyButMask::MOD1));

        assert_eq!(
            modifiers_to_state(&["control", "alt"]),
            KeyButMask::from(u16::from(KeyButMask::CONTROL) | u16::from(KeyButMask::MOD1))
        );
    }

    #[test]
    fn idle_reaper_selects_only_sessions_past_the_ttl() {
        use super::{stale_cursor_ids, MPX_IDLE_TTL};
        let now = std::time::Instant::now();
        let mut last_use = std::collections::HashMap::new();
        last_use.insert("fresh".to_owned(), now);
        last_use.insert(
            "old".to_owned(),
            now - (MPX_IDLE_TTL + std::time::Duration::from_secs(60)),
        );
        last_use.insert("edge".to_owned(), now - MPX_IDLE_TTL);
        let mut stale = stale_cursor_ids(&last_use, now, MPX_IDLE_TTL);
        stale.sort();
        assert_eq!(stale, vec!["edge".to_owned(), "old".to_owned()]);
        assert!(stale_cursor_ids(&std::collections::HashMap::new(), now, MPX_IDLE_TTL).is_empty());
    }

    fn end_session_after_click(pool: &mut super::Mpx, cursor_id: &str, opened: &[u64]) {
        pool.mark_used(cursor_id);
        pool.track_click_popups(cursor_id, opened.iter().copied());
        pool.forget(cursor_id);
    }

    #[test]
    fn a_second_end_leaves_the_master_to_the_pending_popup_waiter() {
        let mut pool = super::mpx();
        let id = "popup-test-double-end";
        end_session_after_click(&mut pool, id, &[0x7fff_0001]);
        let due = pool.popups[id].removal_due;
        assert!(due.is_some());
        pool.forget(id);
        assert_eq!(pool.popups[id].removal_due, due);
        assert!(!pool.last_use.contains_key(id));
    }

    #[test]
    fn an_end_without_tracked_popups_releases_the_master_at_once() {
        let mut pool = super::Mpx::default();
        let id = "popup-test-no-popup";
        end_session_after_click(&mut pool, id, &[]);
        assert!(!pool.popups.contains_key(id));
        assert!(!pool.last_use.contains_key(id));
    }

    #[test]
    fn a_click_that_opens_nothing_keeps_earlier_tracked_popups() {
        let mut pool = super::Mpx::default();
        let id = "popup-test-union";
        pool.track_click_popups(id, [5, 3]);
        pool.track_click_popups(id, []);
        pool.track_click_popups(id, [3, 7]);
        assert_eq!(pool.popups[id].windows, [3, 5, 7]);
    }

    #[test]
    fn reusing_an_ended_session_disowns_its_popup_waiter() {
        let mut pool = super::mpx();
        let id = "popup-test-reuse";
        end_session_after_click(&mut pool, id, &[0x7fff_0003]);
        assert!(pool.popups[id].removal_due.is_some());
        pool.mark_used(id);
        assert!(pool.popups[id].removal_due.is_none());
        pool.forget(id);
        assert!(pool.popups[id].removal_due.is_some());
    }

    #[test]
    fn a_popup_that_remaps_during_the_quiet_wait_holds_the_master_until_the_deadline() {
        use super::{popup_wait_over, MPX_POPUP_QUIET};
        let now = std::time::Instant::now();
        let deadline = now + std::time::Duration::from_secs(60);
        let quiet_elapsed = Some(now - MPX_POPUP_QUIET * 2);
        let mut quiet = quiet_elapsed;
        assert!(!popup_wait_over(Some(true), &mut quiet, deadline));
        assert_eq!(quiet, None);
        assert!(!popup_wait_over(Some(false), &mut quiet, deadline));
        assert!(quiet.is_some());
        let mut quiet = quiet_elapsed;
        assert!(!popup_wait_over(None, &mut quiet, deadline));
        assert_eq!(quiet, None);
        let mut quiet = quiet_elapsed;
        assert!(popup_wait_over(Some(false), &mut quiet, deadline));
        assert!(popup_wait_over(Some(true), &mut None, now));
    }

    #[test]
    fn a_remapped_popup_follows_its_new_live_owner_without_recreating_or_stamping_it() {
        use super::{ClaimedPair, Mpx, PopupOwnerGone};
        let mut pool = Mpx::default();
        let pair = |id| ClaimedPair {
            pointer_id: id,
            keyboard_id: id + 1,
            pointer_name: String::new(),
            added: false,
        };
        pool.track_click_popups("ctx", [90_001, 90_002]);
        assert!(pool.popup_owner(90_001).unwrap_err().is::<PopupOwnerGone>());
        pool.attach("ctx", pair(90), None);
        assert_eq!(pool.popup_owner(90_001).unwrap(), "ctx");
        assert!(pool.popup_owner(90_003).is_err());
        pool.track_click_popups("combo", [90_001]);
        assert_eq!(pool.popups["ctx"].windows, [90_002]);
        assert!(pool.popup_owner(90_001).unwrap_err().is::<PopupOwnerGone>());
        pool.attach("combo", pair(93), None);
        assert_eq!(pool.popup_owner(90_001).unwrap(), "combo");
        assert!(pool.last_use.is_empty());
    }

    #[test]
    fn slave_pointer_name_fits_evdev_uinput_limit() {
        let mut pool = super::Mpx::default();
        for cursor_id in ["m".repeat(200), "cursor-鼠".repeat(50)] {
            let name = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
            assert!(
                name.len() <= 78,
                "evdev 0.12 requires uinput names to be at most 78 bytes, got {}",
                name.len()
            );
        }

        let cursor_id = "same-long-cursor".repeat(20);
        let first = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
        let second = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
        assert_ne!(first, second, "truncation must retain the unique nonce");
        assert!(first.ends_with(UINPUT_POINTER_SUFFIX));
        assert!(second.ends_with(UINPUT_POINTER_SUFFIX));
    }

    #[test]
    fn uinput_name_normalization_covers_byte_boundaries_and_multibyte_text() {
        let exact = "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES);
        assert_eq!(normalize_uinput_device_name(&exact), exact);

        let overlong_ascii = "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES + 1);
        assert_eq!(
            normalize_uinput_device_name(&overlong_ascii),
            "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES)
        );

        let exact_multibyte = format!("{}鼠", "a".repeat(75));
        assert_eq!(exact_multibyte.len(), EVDEV_UINPUT_NAME_MAX_BYTES);
        assert_eq!(
            normalize_uinput_device_name(&exact_multibyte),
            exact_multibyte
        );

        let split_multibyte = format!("{}鼠", "a".repeat(77));
        let normalized = normalize_uinput_device_name(&split_multibyte);
        assert_eq!(normalized, "a".repeat(77));
        assert!(normalized.is_char_boundary(normalized.len()));

        assert_eq!(
            normalize_uinput_device_name("CUA\0pointer\n"),
            "CUA_pointer_"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn uinput_creation_panic_is_contained_and_daemon_worker_remains_usable() {
        let failed = tokio::task::spawn_blocking(|| {
            guarded_uinput_creation::<()>("panic", |_| panic!("synthetic evdev panic"))
        })
        .await
        .expect("the blocking worker must not unwind");
        let error = failed.expect_err("the panic must become an error");
        assert!(is_uinput_unavailable(&error));
        assert!(error.to_string().contains("device creation panicked"));

        let subsequent = tokio::task::spawn_blocking(|| {
            guarded_uinput_creation("subsequent", |name| Ok(name.to_owned()))
        })
        .await
        .expect("the runtime must remain usable after the contained panic")
        .expect("a subsequent device operation must succeed");
        assert_eq!(subsequent, "subsequent");
    }

    #[test]
    fn uinput_creation_error_is_stably_typed() {
        let error =
            guarded_uinput_creation::<()>("failure", |_| anyhow::bail!("permission denied"))
                .expect_err("the injected builder error must be returned");
        assert!(is_uinput_unavailable(&error));
        assert_eq!(
            error.to_string(),
            "Linux uinput device unavailable: permission denied"
        );
    }

    #[test]
    #[ignore = "requires a writable /dev/uinput device"]
    fn real_uinput_accepts_normalized_overlong_multibyte_name() {
        let overlong_name = format!("CUA {}{UINPUT_POINTER_SUFFIX}", "鼠".repeat(100));
        let device = create_uinput_pointer(&overlong_name)
            .expect("normalized device name should create a real uinput pointer");
        drop(device);
    }

    #[test]
    fn an_unsafe_hotplug_session_refuses_master_pointer_creation() {
        let error = super::Mpx::default()
            .ensure_master(
                super::Request::default(),
                std::ptr::null_mut(),
                "regression-test",
                true,
            )
            .expect_err("the creation choke point must refuse before touching X11 or uinput");
        assert!(is_uinput_unavailable(&error));
        assert!(error.to_string().contains("delivery_mode='foreground'"));
    }

    #[test]
    fn sample_linear_function() {
        let pts = sample_function("x", 0.0, 10.0, 11).unwrap();
        assert_eq!(pts.len(), 11);
        assert_eq!(pts.first().unwrap(), &(0.0, 0.0));
        assert_eq!(pts.last().unwrap(), &(10.0, 10.0));
        assert!((pts[5].0 - 5.0).abs() < 1e-9 && (pts[5].1 - 5.0).abs() < 1e-9);
    }

    #[test]
    fn sample_affine_and_trig() {
        let pts = sample_function("2*x+1", 0.0, 4.0, 5).unwrap();
        for (x, y) in pts {
            assert!((y - (2.0 * x + 1.0)).abs() < 1e-9);
        }
        // sin(x) parses and yields finite, bounded values.
        let s = sample_function("100+50*sin(x)", 0.0, std::f64::consts::TAU, 40).unwrap();
        assert!(s.iter().all(|(_, y)| (49.9..=150.1).contains(y)));
    }

    #[test]
    fn invalid_expression_errors() {
        assert!(sample_function("x +", 0.0, 1.0, 4).is_err());
        assert!(sample_function("3*z", 0.0, 1.0, 4).is_err()); // unknown var
    }

    #[test]
    fn non_finite_points_are_dropped() {
        // ln(x) is -inf/NaN for x<=0; the finite tail must still sample.
        let pts = sample_function("ln(x)", -2.0, 5.0, 50).unwrap();
        assert!(pts.iter().all(|(_, y)| y.is_finite()));
        assert!(pts.len() >= 2);
    }

    #[test]
    fn a_drag_follows_its_path_by_arc_length_and_never_overshoots() {
        let corner = [(0, 0), (10, 0), (10, 10)];
        for (fraction, point) in [
            (-0.5, (0.0, 0.0)),
            (0.25, (5.0, 0.0)),
            (0.5, (10.0, 0.0)),
            (0.75, (10.0, 5.0)),
            (2.0, (10.0, 10.0)),
        ] {
            assert_eq!(along_path(&corner, fraction).unwrap(), point, "{fraction}");
        }
        // Repeated points take no time, and compositor points stay fractional.
        assert_eq!(along_path(&[(5, 5), (5, 5)], 0.3).unwrap(), (5.0, 5.0));
        let fractional = [(0.25, 1.5), (0.25, 1.5), (1.25, 1.5)];
        assert_eq!(along_path(&fractional, 0.5).unwrap(), (0.75, 1.5));
    }

    #[test]
    fn a_drag_path_without_finite_points_is_refused() {
        assert!(along_path::<f64>(&[], 0.0).is_err());
        assert!(along_path(&[(f64::NAN, 0.0)], 0.0).is_err());
        assert!(along_path(&[(f64::MAX, 0.0), (-f64::MAX, 0.0)], 0.0).is_err());
    }
}

#[cfg(test)]
mod mpx_pool_tests {
    use super::{mpx_owner::Owner, pair_claimable, pair_holder, MasterMode, PairHolder};

    fn this_process() -> Owner {
        Owner::current().expect("procfs identity")
    }

    #[test]
    fn an_empty_mark_frees_a_pair_and_a_token_names_its_holder() {
        let owner = this_process();
        let name = format!("{} pointer", owner.master_name(1));
        assert_eq!(pair_holder(Some(b""), &name), PairHolder::Free);
        assert_eq!(
            pair_holder(
                Some(owner.holder_token().as_bytes()),
                "CUA anything pointer"
            ),
            PairHolder::Owner(owner.clone())
        );
        // A pair with no mark yet is held by the creator named in its name.
        assert_eq!(pair_holder(None, &name), PairHolder::Owner(owner));
        // Legacy names, foreign masters and unverifiable marks are never ours.
        assert_eq!(
            pair_holder(None, "CUA cursor mp-12-3 pointer"),
            PairHolder::Unknown
        );
        assert_eq!(
            pair_holder(None, "Virtual core pointer"),
            PairHolder::Unknown
        );
        assert_eq!(pair_holder(Some(b"?"), &name), PairHolder::Unknown);
    }

    #[test]
    fn only_free_pairs_and_pairs_whose_holder_is_gone_are_taken() {
        let owner = this_process();
        assert!(pair_claimable(&PairHolder::Free, |_| panic!(
            "free needs no check"
        )));
        assert!(pair_claimable(&PairHolder::Owner(owner.clone()), |_| true));
        assert!(!pair_claimable(&PairHolder::Owner(owner.clone()), |_| {
            false
        }));
        assert!(!pair_claimable(&PairHolder::Unknown, |_| true));
        // This live process's own pair is never taken from under it.
        assert!(!pair_claimable(&PairHolder::Owner(owner.clone()), |held| {
            held.stale_in(&owner)
        }));
    }

    #[test]
    fn only_a_remove_mpx_masters_value_of_1_turns_removal_on() {
        assert_eq!(MasterMode::from_env(Some("1")), MasterMode::Remove);
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
        ] {
            assert_eq!(MasterMode::from_env(value), MasterMode::Pool, "{value:?}");
        }
    }

    #[test]
    fn the_startup_reaper_pools_gone_holders_and_with_removal_also_removes_free_pairs_of_gone_creators(
    ) {
        let owner = this_process();
        let held = PairHolder::Owner(owner);
        let unread = || -> bool { panic!("only a free pair under removal reads its creator") };
        for mode in [MasterMode::Pool, MasterMode::Remove] {
            assert!(mode.reaps(&held, |_| true, unread), "{mode:?}");
            assert!(!mode.reaps(&held, |_| false, unread), "{mode:?}");
            assert!(
                !mode.reaps(&PairHolder::Unknown, |_| true, unread),
                "{mode:?}"
            );
        }
        assert!(!MasterMode::Pool.reaps(&PairHolder::Free, |_| true, unread));
        assert!(MasterMode::Remove.reaps(&PairHolder::Free, |_| true, || true));
        assert!(!MasterMode::Remove.reaps(&PairHolder::Free, |_| true, || false));
    }

    /// trycua/cua#7325: removing any XI2 master device segfaults every running
    /// Qt 6.5+ client on the display (QTBUG-146876). Only the opt-in removal
    /// may issue one; by default pairs are pooled for the X server's lifetime.
    #[test]
    fn no_code_path_removes_an_xi2_master_device() {
        let forbidden = ["XIRemove", "Master"].concat();
        let shell = ["remove", "-master"].concat();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (line_no, line) in text.lines().enumerate() {
                        let code = line.split("//").next().unwrap_or("");
                        if code.contains(&forbidden) || code.contains(&shell) {
                            offenders.push(format!("{}:{}", path.display(), line_no + 1));
                        }
                    }
                }
            }
        }
        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/input/mpx.rs");
        let text = std::fs::read_to_string(&input).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let body = |head: &str, end: &str| {
            let start = lines.iter().position(|line| line.contains(head)).unwrap();
            let len = lines[start..].iter().position(|line| *line == end).unwrap();
            start + 1..start + len + 2
        };
        let call = ["remove_master_", "pointer("].concat();
        let opt_in = body(&format!("fn {call}"), "}");
        let retire = body("fn retire(", "    }");
        let calls: Vec<usize> = (1..=lines.len())
            .filter(|&n| lines[n - 1].contains(&call) && !opt_in.contains(&n))
            .collect();
        assert!(
            calls.len() == 1 && retire.contains(&calls[0]),
            "the opt-in removal is called only from MasterMode::retire: {calls:?}"
        );
        offenders.retain(|at| {
            at.rsplit_once(':')
                .filter(|(file, _)| std::path::Path::new(file) == input)
                .and_then(|(_, line)| line.parse::<usize>().ok())
                .is_none_or(|line| !opt_in.contains(&line))
        });
        assert!(
            offenders.is_empty(),
            "XI2 master removal crashes Qt 6.5+ apps (#7325): {offenders:?}"
        );
    }
}
