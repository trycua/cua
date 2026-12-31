// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Windows overlay surface: one small layered window per cursor.
//!
//! The windows live on a thread of their own that answers their messages. The
//! overlay's host thread parks while nothing moves, and a window whose thread
//! does not answer would hang every broadcast on the desktop.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use cua_driver_core::agent_cursor::OverlayUnavailableReason;
use cursor_overlay::capture_exclusion::{ExclusionStart, OverlayCaptureExcluder};
use cursor_overlay::{
    Display, Opened, OverlaySurface, SessionKey, SurfaceLost, Tile, OVERLAY, RESTACK_EVERY,
};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindow, GetWindowLongPtrW,
    IsWindow, PeekMessageW, PostThreadMessageW, RegisterClassExW, RemovePropW, SetPropW,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, SystemParametersInfoW, UpdateLayeredWindow,
    GWL_EXSTYLE, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, MSG, PM_NOREMOVE,
    SET_WINDOW_POS_FLAGS, SPI_GETCLIENTAREAANIMATION, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_QUIT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// Window class, by which other processes recognize the overlay.
const CLASS: PCWSTR = w!("Cua.AgentCursorOverlay");
/// Tells Explorer that the window never makes the desktop full screen, which
/// would silence notifications and lower the taskbar.
const NON_RUDE: PCWSTR = w!("NonRudeHWND");
/// Asks the window thread for one more window.
const CREATE: u32 = WM_APP;

struct CursorWindow {
    id: HWND,
    shown: bool,
    /// The artwork it holds. No tile has serial 0.
    serial: u64,
    origin: (i32, i32),
}

pub(super) struct LayeredSurface {
    thread: WindowThread,
    windows: HashMap<SessionKey, CursorWindow>,
    /// Hidden windows for the next new cursor.
    spare: Vec<CursorWindow>,
    /// Which windows were stacked where, and when.
    stacked: (Vec<(HWND, Option<u64>)>, Instant),
}

impl LayeredSurface {
    pub(super) fn open() -> Opened {
        let failed = |error: String| {
            tracing::error!("cursor overlay: {error}");
            OverlayUnavailableReason::InitializationFailed
        };
        // Cursor positions are physical pixels.
        crate::dpi::use_per_monitor_v2_for_current_thread().map_err(failed)?;
        if crate::dpi::monitors().is_empty() {
            return Err(OverlayUnavailableReason::NoDisplay);
        }
        Ok(Box::new(Self {
            thread: WindowThread::start().map_err(failed)?,
            windows: HashMap::new(),
            spare: Vec::new(),
            stacked: (Vec::new(), Instant::now()),
        }))
    }

    fn hide_all_but(&mut self, tiles: &[Tile]) {
        let shown = |key: &SessionKey| tiles.iter().any(|tile| tile.session == *key);
        let gone: Vec<SessionKey> = self
            .windows
            .keys()
            .filter(|key| !shown(key))
            .cloned()
            .collect();
        for mut window in gone.iter().filter_map(|key| self.windows.remove(key)) {
            unsafe {
                let _ = ShowWindow(window.id, SW_HIDE);
            }
            window.shown = false;
            self.spare.push(window);
        }
        if !gone.is_empty() {
            unsafe {
                let _ = DwmFlush();
            }
        }
    }

    /// Give `tile`'s window its pixels and place. It may still be hidden.
    fn draw(&mut self, tile: &Tile) -> Result<HWND, SurfaceLost> {
        let window = match self
            .windows
            .remove(&tile.session)
            .or_else(|| self.spare.pop())
        {
            Some(window) => window,
            None => self.thread.create()?,
        };
        let origin = tile.origin();
        if window.serial != tile.serial {
            paint(window.id, tile).map_err(|error| lost("UpdateLayeredWindow", error))?;
        } else if window.origin != origin {
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            unsafe { SetWindowPos(window.id, None, origin.0, origin.1, 0, 0, flags) }
                .map_err(|error| lost("SetWindowPos", error))?;
        }
        let id = window.id;
        let window = CursorWindow {
            serial: tile.serial,
            origin,
            ..window
        };
        self.windows.insert(tile.session.clone(), window);
        Ok(id)
    }

    /// Stack `order`, bottom first, each window directly above its pin.
    fn restack(&mut self, order: Vec<(HWND, Option<u64>)>) {
        let (stacked, at) = &self.stacked;
        if *stacked == order && at.elapsed() < RESTACK_EVERY {
            return;
        }
        // Several cursors over one window stack on each other, not swapped.
        let mut above: HashMap<u64, HWND> = HashMap::new();
        for &(window, pin) in &order {
            let pin = pin.filter(|pin| unsafe { IsWindow(Some(handle(*pin))) }.as_bool());
            match pin {
                Some(pin) => {
                    let below = above.insert(pin, window).unwrap_or_else(|| handle(pin));
                    stack_above(window, below);
                }
                None => raise(window),
            }
        }
        self.stacked = (order, Instant::now());
    }
}

impl OverlaySurface for LayeredSurface {
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
        let displays = crate::dpi::monitors().into_iter().map(|monitor| {
            let (left, top, right, bottom) = monitor.bounds;
            Display {
                x: f64::from(left),
                y: f64::from(top),
                width: f64::from(right - left),
                height: f64::from(bottom - top),
                scale: monitor.scale,
                pixels_per_unit: 1.0,
            }
        });
        Ok(displays.collect())
    }

    /// "Animation effects" in the accessibility settings.
    fn prefers_reduced_motion(&self) -> bool {
        let mut animates = BOOL(1);
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to the address.
        let read = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some(std::ptr::from_mut(&mut animates).cast()),
                Default::default(),
            )
        };
        read.is_ok() && !animates.as_bool()
    }

    fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost> {
        self.hide_all_but(tiles);
        let mut order = Vec::with_capacity(tiles.len());
        for tile in tiles {
            order.push((self.draw(tile)?, tile.pin));
        }
        self.restack(order);
        for window in self.windows.values_mut().filter(|window| !window.shown) {
            place(window.id, None, SWP_NOZORDER | SWP_SHOWWINDOW);
            window.shown = true;
        }
        Ok(())
    }

    fn excluded_window_ids(&self) -> Vec<u64> {
        let windows = self.windows.values().chain(&self.spare);
        windows.map(|window| window.id.0 as u64).collect()
    }
}

fn handle(id: u64) -> HWND {
    HWND(id as *mut _)
}

fn lost(call: &str, error: windows::core::Error) -> SurfaceLost {
    SurfaceLost(format!("{call}: {error}"))
}

/// Restack or show `window` without moving, sizing or activating it.
fn place(window: HWND, after: Option<HWND>, flags: SET_WINDOW_POS_FLAGS) {
    let flags = flags | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    unsafe {
        let _ = SetWindowPos(window, after, 0, 0, 0, 0, flags);
    }
}

/// Put `window` on top of the ordinary windows. `HWND_TOP` obeys the
/// foreground lock and may do nothing. Entering and leaving the topmost band
/// does not, and it ends at the front of the ordinary band.
fn raise(window: HWND) {
    place(window, Some(HWND_TOPMOST), SET_WINDOW_POS_FLAGS(0));
    place(window, Some(HWND_NOTOPMOST), SET_WINDOW_POS_FLAGS(0));
}

/// Put `window` directly above `below`, so whatever covers `below` covers the
/// cursor too. Windows can only insert *below* a window, hence the detour over
/// the one that is above `below` now.
fn stack_above(window: HWND, below: HWND) {
    let above = || {
        unsafe { GetWindow(below, GW_HWNDPREV) }
            .ok()
            .filter(|w| !w.is_invalid())
    };
    if above() == Some(window) {
        return;
    }
    let topmost = unsafe { GetWindowLongPtrW(below, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0;
    if !topmost {
        // Nothing else takes a window out of the topmost band again.
        place(window, Some(HWND_NOTOPMOST), SET_WINDOW_POS_FLAGS(0));
    }
    let top = if topmost { HWND_TOPMOST } else { HWND_TOP };
    match above() {
        Some(done) if done == window => {}
        above => place(window, Some(above.unwrap_or(top)), SET_WINDOW_POS_FLAGS(0)),
    }
}

/// Make `tile` the window's content, size and position in one step.
fn paint(window: HWND, tile: &Tile) -> windows::core::Result<()> {
    let (width, height) = (tile.width as i32, tile.height as i32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // Top row first.
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let pixels = tile.bgra();
    let size = SIZE {
        cx: width,
        cy: height,
    };
    let origin = tile.origin();
    let to = POINT {
        x: origin.0,
        y: origin.1,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        let dc = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let updated = bitmap.and_then(|bitmap| {
            // SAFETY: the DIB holds `width * height` four-byte pixels, the size
            // of `pixels`, and nothing else has it yet.
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
            let previous = SelectObject(dc, bitmap.into());
            let from = POINT::default();
            let updated = UpdateLayeredWindow(
                window,
                None,
                Some(&to),
                Some(&size),
                Some(dc),
                Some(&from),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(dc, previous);
            let _ = DeleteObject(bitmap.into());
            updated
        });
        let _ = DeleteDC(dc);
        updated
    }
}

/// The thread that owns every overlay window. Its windows go with it.
struct WindowThread {
    id: u32,
    created: Receiver<isize>,
}

impl WindowThread {
    fn start() -> Result<Self, String> {
        let (ready, started) = channel();
        let (reply, created) = channel();
        std::thread::Builder::new()
            .name("cua-overlay-win".into())
            .spawn(move || {
                let run = crate::dpi::owned_thread(move || run_window_thread(&ready, &reply));
                if let Err(error) = run() {
                    tracing::error!("cursor overlay: {error}");
                }
            })
            .map_err(|error| format!("cannot start the window thread: {error}"))?;
        let id = started
            .recv()
            .map_err(|_| "the window thread stopped".to_owned())?;
        Ok(Self { id, created })
    }

    fn create(&self) -> Result<CursorWindow, SurfaceLost> {
        unsafe { PostThreadMessageW(self.id, CREATE, WPARAM(0), LPARAM(0)) }
            .map_err(|error| lost("PostThreadMessage", error))?;
        let id = self.created.recv().unwrap_or_default();
        if id == 0 {
            return Err(SurfaceLost("cannot create a cursor window".into()));
        }
        let id = HWND(id as *mut _);
        exclusion().add(id);
        Ok(CursorWindow {
            id,
            shown: false,
            serial: 0,
            origin: (0, 0),
        })
    }
}

impl Drop for WindowThread {
    fn drop(&mut self) {
        exclusion().windows.clear();
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn run_window_thread(ready: &Sender<u32>, reply: &Sender<isize>) {
    let mut message = MSG::default();
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // Fails when an earlier window thread registered it already.
        RegisterClassExW(&class);
        // Creates the message queue, so no request can get lost.
        let _ = PeekMessageW(&mut message, None, WM_APP, WM_APP, PM_NOREMOVE);
        let _ = ready.send(GetCurrentThreadId());
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if message.hwnd.is_invalid() && message.message == CREATE {
                let _ = reply.send(create_window(&class));
            } else {
                DispatchMessageW(&message);
            }
        }
    }
}

/// A hidden window that lets every click through and never takes focus.
/// Returns 0 when Windows refuses.
unsafe fn create_window(class: &WNDCLASSEXW) -> isize {
    let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    // It has no title, and window lists leave out untitled windows.
    let created = CreateWindowExW(
        ex_style,
        CLASS,
        PCWSTR::null(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        None,
        None,
        Some(class.hInstance),
        None,
    );
    let window = match created {
        Ok(window) => window,
        Err(error) => {
            tracing::error!("cursor overlay: CreateWindowEx: {error}");
            return 0;
        }
    };
    let marker = HANDLE(std::ptr::without_provenance_mut(1));
    if let Err(error) = SetPropW(window, NON_RUDE, Some(marker)) {
        tracing::warn!("cursor overlay: cannot set NonRudeHWND: {error}");
    }
    window.0 as isize
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Nobody closes a cursor from outside, and its pixels already have the
        // new monitor's scale.
        WM_CLOSE | WM_DPICHANGED => return LRESULT(0),
        WM_DISPLAYCHANGE => OVERLAY.wake(),
        WM_DESTROY => {
            let _ = RemovePropW(window, NON_RUDE);
        }
        _ => {}
    }
    DefWindowProcW(window, message, wparam, lparam)
}

/// Name reported in `agent_overlay_capture.method`.
pub const CAPTURE_EXCLUSION_METHOD: &str = "win32_display_affinity_exclude_from_capture";

/// The overlay's windows and whether captures leave them out now.
struct Exclusion {
    active: bool,
    windows: Vec<isize>,
}

static EXCLUSION: Mutex<Exclusion> = Mutex::new(Exclusion {
    active: false,
    windows: Vec::new(),
});

fn exclusion() -> MutexGuard<'static, Exclusion> {
    EXCLUSION.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Exclusion {
    /// A window created during a capture is left out of it as well.
    fn add(&mut self, window: HWND) {
        self.windows.push(window.0 as isize);
        if self.active {
            if let Err(error) = self.apply(&[window.0 as isize]) {
                tracing::warn!("cursor overlay: {error}");
            }
        }
    }

    fn set(&mut self, active: bool) -> Result<(), String> {
        self.active = active;
        self.apply(&self.windows)
    }

    fn apply(&self, windows: &[isize]) -> Result<(), String> {
        let (affinity, name) = if self.active {
            (WDA_EXCLUDEFROMCAPTURE, "WDA_EXCLUDEFROMCAPTURE")
        } else {
            (WDA_NONE, "WDA_NONE")
        };
        let set =
            |window: &isize| unsafe { SetWindowDisplayAffinity(HWND(*window as *mut _), affinity) };
        // Every window is tried, and the first refusal is reported.
        let results: Vec<_> = windows.iter().map(set).collect();
        results
            .into_iter()
            .collect::<Result<(), _>>()
            .map_err(|error| {
                format!(
                "SetWindowDisplayAffinity({name}) failed on the agent cursor overlay: {error}; \
                 excluding it from desktop captures requires Windows 10 version 2004 or later"
            )
            })
    }
}

/// Keeps the overlay out of one desktop capture the Driver takes.
///
/// `WDA_EXCLUDEFROMCAPTURE` removes a window from every capture DWM serves
/// while it stays on the monitor. It lasts for one capture: a permanent
/// affinity would hide the cursor from recordings, which must show it.
pub struct CaptureExcluder;

impl OverlayCaptureExcluder for CaptureExcluder {
    type Hidden = ();

    fn exclude(&self) -> ExclusionStart<()> {
        let excluded = exclusion().set(true);
        if !OVERLAY.may_show_pixels() {
            return ExclusionStart::NotPresent { hold: Some(()) };
        }
        match excluded {
            Ok(()) => {
                // One flush can end a composition that started before the
                // affinity changed. The next frame is the first one after it.
                for _ in 0..2 {
                    unsafe {
                        let _ = DwmFlush();
                    }
                }
                ExclusionStart::Excluded {
                    method: CAPTURE_EXCLUSION_METHOD,
                    hidden: (),
                }
            }
            Err(reason) => ExclusionStart::Unsupported {
                reason,
                hold: Some(()),
            },
        }
    }

    fn restore(&self, (): ()) {
        if let Err(error) = exclusion().set(false) {
            tracing::warn!("cursor overlay: {error}");
        }
    }
}
