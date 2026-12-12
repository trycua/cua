// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! All tracked moves and display removals share one gate. Native writes never
//! run while holding the virtual-display handle map's mutex.

use std::sync::{Mutex, MutexGuard, Once};
use std::time::Duration;

use core_foundation::base::{CFRelease, TCFType};
use core_foundation::string::{CFString, CFStringRef};
use cua_driver_contract::SetWindowFrameInput;
use cua_driver_core::parked_windows::{Display, Frame, Journal, Placement, WindowIdentity};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSRect;

use crate::tools::set_window_frame::{mutate_and_verify, FrameOutcome};

static JOURNAL: Mutex<Option<Journal>> = Mutex::new(None);
static STARTUP: Once = Once::new();

extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const std::ffi::c_void;
    fn CFUUIDCreateString(
        allocator: *const std::ffi::c_void,
        uuid: *const std::ffi::c_void,
    ) -> CFStringRef;
}

fn directory() -> std::path::PathBuf {
    cua_driver_core::paths::AppPaths::for_namespace(cua_driver_core::paths::RELEASE_NAMESPACE)
        .state_dir
        .join("window-recovery")
}

fn gate() -> MutexGuard<'static, Option<Journal>> {
    JOURNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn journal(state: &mut Option<Journal>) -> Result<&mut Journal, String> {
    if state.is_none() {
        *state = Some(Journal::open(&directory())?);
    }
    state
        .as_mut()
        .ok_or_else(|| "window recovery journal unavailable".into())
}

pub(crate) fn recover_at_startup() {
    STARTUP.call_once(|| {
        // Registry construction without saved work has no native side effects.
        if !directory().join("parked-windows.json").exists() {
            return;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("window-recovery".into())
            .spawn(|| {
                if let Err(error) = recover_pending() {
                    tracing::warn!(%error, "parked window recovery deferred");
                }
            })
        {
            tracing::warn!(%error, "could not start parked window recovery");
        }
    });
}

pub(crate) fn recover_pending() -> Result<(), String> {
    let mut state = gate();
    let journal = journal(&mut state)?;
    // Entries on a display still owned by this process are not crash leftovers.
    let live: Vec<_> = crate::virtual_display::list()
        .iter()
        .map(|d| d.display_id)
        .collect();
    restore(journal, |p| !live.contains(&p.agent_display_id), true)
}

fn process_start(pid: u32) -> Option<(u64, u64)> {
    let pid = i32::try_from(pid).ok()?;
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        );
        (written == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }
}

fn window_frame(window_id: u32) -> Option<Frame> {
    crate::windows::window_bounds_by_id(window_id).map(|b| Frame {
        x: b.x,
        y: b.y,
        width: b.width,
        height: b.height,
    })
}

/// NSScreen's visible frame excludes the Dock and menu bar. Convert its
/// bottom-left coordinates to the WindowServer's top-left point coordinates.
fn user_displays() -> Result<Vec<Display>, String> {
    let agent_ids: Vec<_> = crate::virtual_display::list()
        .iter()
        .map(|d| d.display_id)
        .collect();
    crate::ax::main_thread::run_ax_mutation(
        std::process::id() as i32,
        Duration::from_secs(2),
        move || unsafe {
            let main = core_graphics::display::CGMainDisplayID();
            let height = core_graphics::display::CGDisplayBounds(main).size.height;
            let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
            let count: usize = msg_send![screens, count];
            let mut result = Vec::new();
            for i in 0..count {
                let screen: *mut AnyObject = msg_send![screens, objectAtIndex: i];
                let description: *mut AnyObject = msg_send![screen, deviceDescription];
                let key = objc2_foundation::NSString::from_str("NSScreenNumber");
                let number: *mut AnyObject = msg_send![description, objectForKey: &*key];
                if number.is_null() {
                    continue;
                }
                let id: u32 = msg_send![number, unsignedIntValue];
                if agent_ids.contains(&id) {
                    continue;
                }
                let uuid = CGDisplayCreateUUIDFromDisplayID(id);
                if uuid.is_null() {
                    continue;
                }
                let text = CFUUIDCreateString(std::ptr::null(), uuid);
                CFRelease(uuid);
                if text.is_null() {
                    continue;
                }
                let uuid = CFString::wrap_under_create_rule(text).to_string();
                let rect: NSRect = msg_send![screen, visibleFrame];
                let frame = Frame {
                    x: rect.origin.x,
                    y: height - rect.origin.y - rect.size.height,
                    width: rect.size.width,
                    height: rect.size.height,
                };
                if frame.valid() {
                    result.push(Display { uuid, frame });
                }
            }
            result
        },
    )
    .map_err(|_| "could not read display work areas on the main thread".into())
}

fn agent_at(frame: Frame) -> Option<u32> {
    crate::virtual_display::list()
        .into_iter()
        .find(|d| {
            Frame {
                x: d.x,
                y: d.y,
                width: d.width,
                height: d.height,
            }
            .contains_center(frame)
        })
        .map(|d| d.display_id)
}

pub(crate) fn move_window(input: &SetWindowFrameInput) -> Result<FrameOutcome, String> {
    let requested = Frame {
        x: input.x,
        y: input.y,
        width: input.width,
        height: input.height,
    };
    if !requested.valid() {
        return Err("invalid window frame".into());
    }
    let window_id = u32::try_from(input.window_id).map_err(|_| "window id out of range")?;
    // A single gate covers capture, write-ahead persistence, mutation and readback.
    // Display removal cannot overtake a move that is still in flight.
    let mut state = gate();
    let target_display = agent_at(requested);
    let tracked = state.as_ref().is_some_and(|j| {
        j.placements()
            .iter()
            .any(|p| p.window.pid == input.pid && p.window.window_id == window_id)
    });
    if target_display.is_none() && !tracked {
        return mutate_and_verify(input);
    }
    if input.pid == std::process::id() {
        return mutate_and_verify(input);
    }
    let identity = WindowIdentity {
        pid: input.pid,
        window_id,
        process_start: process_start(input.pid).ok_or("cannot verify window process identity")?,
    };
    if !matches!(
        crate::windows::resolve_window_owner(input.pid as i32, window_id),
        crate::windows::WindowOwner::SamePid
    ) {
        return Err("cannot verify the owner of the window to park".into());
    }
    let before = window_frame(window_id).ok_or("cannot read window frame before parking")?;
    let journal = journal(&mut state)?;
    if let Some(display_id) = target_display {
        let mut previous = journal
            .placements()
            .iter()
            .find(|p| p.window == identity)
            .cloned();
        if previous
            .as_ref()
            .is_some_and(|p| !p.may_restore(&identity, before, false))
        {
            // A person may have returned the window without using the driver.
            // A later parking action starts from that new placement.
            journal.forget(&identity)?;
            previous = None;
        }
        let placement = if let Some(mut previous) = previous {
            previous.agent_display_id = display_id;
            previous.parked_frame = requested;
            Some(previous)
        } else if agent_at(before).is_none() {
            let display = user_displays()?
                .into_iter()
                .find(|d| d.frame.contains_center(before))
                .ok_or("cannot identify the original user display")?;
            Some(Placement {
                window: identity.clone(),
                original_display: display,
                original_frame: before,
                agent_display_id: display_id,
                parked_frame: requested,
            })
        } else {
            // Windows born on an agent display have no user placement to restore.
            None
        };
        if let Some(placement) = placement {
            journal.park(placement)?;
        }
    }
    let outcome = mutate_and_verify(input);
    if let Some(observed) = window_frame(window_id) {
        if let Some(mut saved) = journal
            .placements()
            .iter()
            .find(|p| p.window == identity)
            .cloned()
        {
            if let Some(display_id) = agent_at(observed) {
                saved.agent_display_id = display_id;
                saved.parked_frame = observed;
                journal.park(saved)?;
            } else {
                // Includes refused moves that left the window on its original screen.
                journal.forget(&identity)?;
            }
        }
    }
    outcome
}

pub(crate) fn remove_display(id: u32) -> Result<(), String> {
    let mut state = gate();
    if let Some(journal) = state.as_mut() {
        // On a readback failure leave the display alive so remove can be retried.
        // Session cleanup retains the durable journal for a later recovery.
        restore(journal, |p| p.agent_display_id == id, false)?;
    }
    crate::virtual_display::remove_untracked(id)
}

fn restore(
    journal: &mut Journal,
    select: impl Fn(&Placement) -> bool,
    after_crash: bool,
) -> Result<(), String> {
    let entries: Vec<_> = journal
        .placements()
        .iter()
        .filter(|p| select(p))
        .cloned()
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    if !crate::permissions::status::accessibility_granted() {
        return Err("Accessibility permission is required to restore parked windows".into());
    }
    let displays = user_displays()?;
    let mut failures = Vec::new();
    for placement in entries {
        let identity = &placement.window;
        match process_start(identity.pid) {
            Some(start) if start != identity.process_start => {
                journal.forget(identity)?;
                continue;
            }
            None => {
                // An unreadable process is not proof it exited. Keep uncertain entries.
                if unsafe { libc::kill(identity.pid as i32, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    journal.forget(identity)?;
                } else {
                    failures.push(identity.window_id);
                }
                continue;
            }
            _ => {}
        }
        let Some(window) = crate::windows::describe_window(identity.window_id) else {
            // WindowServer no longer knows the window; never target another window.
            journal.forget(identity)?;
            continue;
        };
        if window.pid != identity.pid as i32 {
            journal.forget(identity)?;
            continue;
        }
        let current = Frame {
            x: window.bounds.x,
            y: window.bounds.y,
            width: window.bounds.width,
            height: window.bounds.height,
        };
        if !placement.may_restore(identity, current, after_crash) {
            // The user moved/resized it after the last driver action; yield ownership.
            journal.forget(identity)?;
            continue;
        }
        let Some(frame) = placement.return_frame(&displays) else {
            failures.push(identity.window_id);
            continue;
        };
        let input = SetWindowFrameInput {
            pid: identity.pid,
            window_id: identity.window_id.into(),
            x: frame.x,
            y: frame.y,
            width: frame.width,
            height: frame.height,
            session: None,
        };
        match mutate_and_verify(&input) {
            Ok(outcome) if outcome.confirmed => journal.forget(identity)?,
            _ => failures.push(identity.window_id),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "window restoration was not verified for {failures:?}; recovery records retained"
        ))
    }
}

pub(crate) fn list_placements(display_id: u32) -> Vec<Placement> {
    gate()
        .as_ref()
        .map(|j| {
            j.placements()
                .iter()
                .filter(|p| p.agent_display_id == display_id)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}
