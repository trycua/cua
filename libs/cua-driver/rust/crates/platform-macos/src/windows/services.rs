// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows a system service draws for an app: the Open and Save panels of a
//! sandboxed app, and the indicator of a shared window.

use super::*;
type ProcessStartStamp = (u64, u64);
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const MAX_PANEL_SERVICE_CACHE_ENTRIES: usize = 2048;
const PANEL_SERVICE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPanelService {
    stamp: ProcessStartStamp,
    is_panel: bool,
    fetched_at: Instant,
    last_used: u64,
}

struct PanelServiceCache {
    clock: u64,
    entries: HashMap<i32, CachedPanelService>,
}

impl PanelServiceCache {
    fn new() -> Self {
        Self {
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn lookup(&mut self, pid: i32, stamp: ProcessStartStamp, now: Instant) -> Option<bool> {
        let entry = self.entries.get_mut(&pid)?;
        if entry.stamp != stamp
            || now
                .checked_duration_since(entry.fetched_at)
                .unwrap_or(Duration::ZERO)
                >= PANEL_SERVICE_CACHE_TTL
        {
            self.entries.remove(&pid);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.is_panel)
    }

    fn remember(&mut self, pid: i32, stamp: ProcessStartStamp, is_panel: bool, now: Instant) {
        if !self.entries.contains_key(&pid) && self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES
        {
            self.entries.retain(|_, entry| {
                now.checked_duration_since(entry.fetched_at)
                    .unwrap_or(Duration::ZERO)
                    < PANEL_SERVICE_CACHE_TTL
            });
            if self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES {
                if let Some((&oldest, _)) =
                    self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            pid,
            CachedPanelService {
                stamp,
                is_panel,
                fetched_at: now,
                last_used: self.clock,
            },
        );
    }
}

fn panel_service_cache() -> &'static Mutex<PanelServiceCache> {
    static CACHE: OnceLock<Mutex<PanelServiceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PanelServiceCache::new()))
}

/// AppKit's theme-widget XPC service. While something holds a window-sharing
/// capture on an app, macOS attaches a small indicator window to that app,
/// and this service draws the indicator's only control in its own window on
/// top of it.
const THEME_WIDGET_SERVICE_PATH: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/ThemeWidgetControlViewService.xpc/Contents/MacOS/ThemeWidgetControlViewService";

/// The size class of the window-sharing indicator, in points (66 x 20
/// measured on macOS 26). The theme-widget service also hosts controls
/// inside full-size app windows, which this keeps unclassified.
const INDICATOR_WIDTH: std::ops::RangeInclusive<f64> = 32.0..=200.0;
const INDICATOR_HEIGHT: std::ops::RangeInclusive<f64> = 12.0..=40.0;

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Ids of the window-sharing indicators, on screen or retained off screen
/// (issue #3909).
///
/// WindowServer describes an indicator exactly like an ordinary layer-0
/// window owned by the captured app. What sets it apart: it is
/// indicator-sized, and a window of AppKit's theme-widget service lies inside
/// its bounds. Every window is described, whatever `list_windows` was asked
/// to filter, because the service's window belongs to another process.
pub(crate) fn window_sharing_indicator_ids() -> HashSet<u32> {
    window_sharing_indicator_ids_in(&all_descriptions())
}

/// [`window_sharing_indicator_ids`] among windows already read.
pub(crate) fn window_sharing_indicator_ids_in(windows: &[WindowDescription]) -> HashSet<u32> {
    sharing_indicators_in(windows, is_theme_widget_service)
}

/// [`window_sharing_indicator_ids`] over a window list in any order: an
/// indicator-sized layer-0 window enclosing a window of the theme-widget
/// service, owned by another process. Only the owners of enclosed windows
/// are asked about.
fn sharing_indicators_in(
    windows: &[WindowDescription],
    mut is_theme_widget_service: impl FnMut(i32) -> bool,
) -> HashSet<u32> {
    let mut service_pids = HashMap::new();
    windows
        .iter()
        .filter(|host| indicator_shaped(host.layer, &host.bounds))
        .filter(|host| {
            windows.iter().any(|widget| {
                widget.pid != host.pid
                    && widget.window_id != host.window_id
                    && contains(&host.bounds, &widget.bounds)
                    && *service_pids
                        .entry(widget.pid)
                        .or_insert_with(|| is_theme_widget_service(widget.pid))
            })
        })
        .map(|host| host.window_id)
        .collect()
}

pub(crate) fn is_indicator_shaped(window: &WindowInfo) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

pub(crate) fn is_description_indicator_shaped(window: &WindowDescription) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

fn indicator_shaped(layer: i32, bounds: &WindowBounds) -> bool {
    layer == 0
        && INDICATOR_WIDTH.contains(&bounds.width)
        && INDICATOR_HEIGHT.contains(&bounds.height)
}

fn contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

fn path_is_open_save_panel_service(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && path.contains("/com.apple.appkit.xpc.openAndSavePanelService.xpc/")
}

fn is_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    get_stamp: impl FnOnce(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
) -> bool {
    if pid <= 0 {
        return false;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp, now)
        {
            return hit;
        }
    }
    let Some(path) = executable_path(pid) else {
        return false;
    };
    let is_panel = path_is_open_save_panel_service(&path);
    if let Some(stamp) = stamp {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(pid, stamp, is_panel, now);
    }
    is_panel
}

/// Whether `pid` is AppKit's Open and Save Panel Service. Cached by
/// `(pid, kernel start stamp)` with bounded LRU eviction and a 60 s TTL so
/// PID reuse invalidates immediately without calling `proc_pidpath` on every
/// process for every click.
fn is_open_save_panel_service(pid: i32) -> bool {
    is_open_save_panel_service_with(
        panel_service_cache(),
        pid,
        Instant::now(),
        crate::ax::enablement::process_start_stamp,
        executable_for_pid,
    )
}

fn current_user_pids() -> Option<Vec<i32>> {
    // `<sys/proc_info.h>`: `#define PROC_UID_ONLY 4`.
    const PROC_UID_ONLY: u32 = 4;
    unsafe extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let uid = unsafe { libc::geteuid() };
    current_user_pids_with(|buf| {
        let (ptr, len) = match buf {
            Some(slice) => (
                slice.as_mut_ptr().cast(),
                libc::c_int::try_from(std::mem::size_of_val(slice)).ok()?,
            ),
            None => (std::ptr::null_mut(), 0),
        };
        let ret = unsafe { proc_listpids(PROC_UID_ONLY, uid, ptr, len) };
        (ret >= 0).then_some(ret as usize)
    })
}

fn current_user_pids_with(
    mut query: impl FnMut(Option<&mut [i32]>) -> Option<usize>,
) -> Option<Vec<i32>> {
    let pid_size = std::mem::size_of::<i32>();
    let mut min_capacity = 0usize;
    // Retry once with a larger buffer if new processes spawned between sizing
    // and filling; fail closed (`None`) if still filled to capacity so trailing
    // PIDs can never be silently truncated.
    for slack in [32usize, 256usize] {
        let needed = query(None)?;
        if needed == 0 {
            return Some(Vec::new());
        }
        let capacity = needed
            .div_ceil(pid_size)
            .max(min_capacity)
            .checked_add(slack)?;
        let cap_bytes = capacity.checked_mul(pid_size)?;
        let _ = libc::c_int::try_from(cap_bytes).ok()?;
        let mut pids = vec![0i32; capacity];
        let written = query(Some(&mut pids))?;
        if written >= cap_bytes {
            min_capacity = capacity;
            continue;
        }
        pids.truncate(written / pid_size);
        pids.retain(|pid| *pid > 0);
        return Some(pids);
    }
    None
}

/// The current user's processes that are AppKit's Open and Save Panel
/// Service, or `None` when the processes cannot be listed.
fn open_save_panel_service_pids() -> Option<Vec<i32>> {
    current_user_pids().map(|pids| {
        pids.into_iter()
            .filter(|&pid| is_open_save_panel_service(pid))
            .collect()
    })
}

fn is_theme_widget_service(pid: i32) -> bool {
    executable_for_pid(pid).as_deref() == Some(THEME_WIDGET_SERVICE_PATH)
}

/// Every window of the panel service processes `services`, on screen or not,
/// with the windows `extra`, described in one lookup. Nothing is read when no
/// service runs.
///
/// Each service's windows are listed from its own WindowServer connection
/// ([`crate::input::skylight::window_ids_of_pid`]). The full window list is
/// never read: WindowServer reports the service's windows as off screen even
/// while its panel shows (seen on macOS 26), so the on-screen list does not
/// hold them, and describing every window in the session takes seconds on a
/// busy desktop.
///
/// `None` when the services are unknown or the windows of one of them cannot
/// be read.
fn panel_service_windows_with(
    services: Option<Vec<i32>>,
    window_ids_of: impl Fn(i32) -> Option<Vec<u32>>,
    extra: &[u32],
    describe: impl FnOnce(Vec<u32>) -> Option<Vec<WindowDescription>>,
) -> Option<Vec<WindowDescription>> {
    let services = services?;
    let mut ids = Vec::new();
    for &pid in &services {
        ids.extend(window_ids_of(pid)?);
    }
    if ids.is_empty() {
        return Some(Vec::new());
    }
    ids.extend_from_slice(extra);
    ids.sort_unstable();
    ids.dedup();
    let mut windows = describe(ids)?;
    // An id is described for whoever owns it now. Keep only windows a service
    // still owns, and the extras asked for.
    windows.retain(|w| services.contains(&w.pid) || extra.contains(&w.window_id));
    Some(windows)
}

fn panel_service_windows(
    services: Option<Vec<i32>>,
    extra: &[u32],
) -> Option<Vec<WindowDescription>> {
    panel_service_windows_with(
        services,
        crate::input::skylight::window_ids_of_pid,
        extra,
        read_ids,
    )
}

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds.
///
/// Only the windows of the current user's panel services are read, and none
/// when no service runs, so the check never waits on the full window list.
/// It fails closed (`true`) when the services or their windows cannot be read.
pub(crate) fn is_open_save_panel(window: &WindowDescription) -> bool {
    is_open_save_panel_with(window, is_open_save_panel_service, || {
        panel_service_windows(open_save_panel_service_pids(), &[])
    })
}

fn is_open_save_panel_with(
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
    service_windows: impl FnOnce() -> Option<Vec<WindowDescription>>,
) -> bool {
    if is_panel_service(window.pid) {
        return true;
    }
    match service_windows() {
        Some(windows) => is_open_save_panel_in(&windows, window, is_panel_service),
        None => true,
    }
}

fn is_open_save_panel_in(
    windows: &[WindowDescription],
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
) -> bool {
    is_panel_service(window.pid)
        || windows.iter().any(|other| {
            other.pid != window.pid && other.bounds == window.bounds && is_panel_service(other.pid)
        })
}

/// Chrome can own the frame while AppKit's Open and Save Panel Service
/// draws the field and receives its keys. Match the focused frame only.
///
/// The service's windows are read per process with the frame itself
/// ([`panel_service_windows`]): WindowServer does not report them as on screen
/// even while the panel is showing (seen on a macOS 26.5 guest), so an
/// on-screen-only list never finds them.
pub(crate) fn panel_key_recipient(pid: i32, window: u32) -> Option<i32> {
    let is_panel_for_app = move |candidate: i32| {
        let app = unsafe { responsibility_get_pid_responsible_for_pid(candidate) };
        app == pid && is_open_save_panel_service(candidate)
    };
    panel_key_recipient_with(
        || {
            let services = open_save_panel_service_pids()
                .map(|pids| pids.into_iter().filter(|&c| is_panel_for_app(c)).collect());
            panel_service_windows(services, &[window])
        },
        all_descriptions,
        pid,
        window,
        is_panel_for_app,
    )
}

/// The recipient among `service_windows`. When those cannot be read, the full
/// window list still answers: key delivery has no capture deadline to keep,
/// and a route found late beats keys sent to the wrong process.
fn panel_key_recipient_with(
    service_windows: impl FnOnce() -> Option<Vec<WindowDescription>>,
    all_windows: impl FnOnce() -> Vec<WindowDescription>,
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let mut windows = service_windows().unwrap_or_else(all_windows);
    windows.retain(|window| window.layer == 0);
    panel_key_recipient_in(&windows, pid, window, is_panel_for_app)
}

fn panel_key_recipient_in(
    windows: &[WindowDescription],
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let host = windows
        .iter()
        .find(|w| w.window_id == window && w.pid == pid)?;
    let mut matches = windows.iter().filter(|w| {
        w.pid != pid && w.layer == host.layer && w.bounds == host.bounds && is_panel_for_app(w.pid)
    });
    let recipient = matches.next()?.pid;
    matches.all(|w| w.pid == recipient).then_some(recipient)
}

/// Where the keys for a sheet of `pid` really go: the Open and Save Panel
/// Service drawing it over the app's own frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelRoute {
    pub(crate) recipient: i32,
    sheet: u32,
}

/// The sheet whose service may take the keys: the app's focused window, when
/// it is the addressed `window` (or none was addressed), and, with
/// `sheet_only`, when it is a sheet of another window. The last check keeps an
/// ordinary window from paying for a window-list read on every key.
fn panel_sheet(
    focused: crate::ax::exact_target::AxWindowId,
    window: Option<u32>,
    sheet_only: bool,
) -> Option<u32> {
    if window.is_some_and(|w| !focused.is(w)) || (sheet_only && focused.own == focused.root) {
        return None;
    }
    Some(focused.own)
}

impl PanelRoute {
    pub(crate) fn find(pid: i32, window: Option<u32>, sheet_only: bool) -> Option<Self> {
        Self::find_with_focused(pid, window, sheet_only, None)
    }

    /// Like [`Self::find`], reusing `cached_focused` when the caller just read
    /// `AXFocusedWindow` under the same connected `DesktopState` epoch.
    pub(crate) fn find_with_focused(
        pid: i32,
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
    ) -> Option<Self> {
        Self::find_with_focused_and(
            window,
            sheet_only,
            cached_focused,
            || crate::ax::bindings::focused_window_id_of_pid(pid),
            |sheet| panel_key_recipient(pid, sheet),
        )
    }

    fn find_with_focused_and(
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
        read_focused: impl FnOnce() -> Option<crate::ax::exact_target::AxWindowId>,
        resolve_recipient: impl FnOnce(u32) -> Option<i32>,
    ) -> Option<Self> {
        let focused = cached_focused.or_else(read_focused)?;
        let sheet = panel_sheet(focused, window, sheet_only)?;
        resolve_recipient(sheet).map(|recipient| Self { recipient, sheet })
    }

    /// The same sheet is still the app's focused window. Checked before each
    /// key, so a panel that closed mid-send stops the send.
    pub(crate) fn holds(&self, pid: i32, window: Option<u32>) -> bool {
        crate::ax::bindings::focused_window_id_of_pid(pid).is_some_and(|focused| {
            focused.own == self.sheet && window.is_none_or(|w| focused.is(w))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::cover_window, *};

    fn sized(window_id: u32, pid: i32, x: f64, y: f64, side: (f64, f64)) -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x,
                y,
                width: side.0,
                height: side.1,
            },
            ..cover_window(window_id, pid, 0, 1.0, 0.0)
        }
    }

    /// The roster measured in issue #3909: TextEdit's real window, the 66x20
    /// indicator in front of it, and the theme-widget service's 14x14 control
    /// on the indicator. Only the indicator is classified.
    #[test]
    fn the_window_hosting_a_theme_widget_is_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let windows = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10871, TEXTEDIT, 100., 200., (66., 20.)),
            sized(10870, TEXTEDIT, 0., 0., (800., 600.)),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, HashSet::from([10871]));

        // Without the service no window is an indicator, and a widget no
        // window contains marks none.
        assert!(sharing_indicators_in(&windows, |_| false).is_empty());
        let stray = [
            sized(20, SERVICE, 2000., 2000., (14., 14.)),
            windows[2].clone(),
        ];
        assert!(sharing_indicators_in(&stray, |pid| pid == SERVICE).is_empty());
    }

    /// The service also hosts controls inside ordinary app windows (four on
    /// the roster measured in #3910). A full-size host, or one off layer 0,
    /// is not an indicator.
    /// #3910 measured the indicator while macOS retained it off screen; it
    /// is classified the same way, whatever order the windows come in.
    #[test]
    fn an_off_screen_indicator_is_still_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let windows = [
            off(sized(10870, TEXTEDIT, 0., 0., (800., 600.))),
            off(sized(10871, TEXTEDIT, 100., 200., (66., 20.))),
            off(sized(20, SERVICE, 103., 203., (14., 14.))),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, HashSet::from([10871]));
    }

    #[test]
    fn a_full_size_or_accessory_host_is_not_a_sharing_indicator() {
        const APP: i32 = 758;
        const SERVICE: i32 = 900;
        let full_size = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10870, APP, 0., 0., (800., 600.)),
        ];
        assert!(sharing_indicators_in(&full_size, |pid| pid == SERVICE).is_empty());
        let accessory = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            WindowDescription {
                layer: 3,
                ..sized(10871, APP, 100., 200., (66., 20.))
            },
        ];
        assert!(sharing_indicators_in(&accessory, |pid| pid == SERVICE).is_empty());
    }

    #[test]
    fn panel_keys_require_a_unique_service_over_the_addressed_frame() {
        let mut frame = cover_window(20684, 800, MODAL_PANEL_LAYER, 1.0, 0.0);
        frame.bounds.x = -1200.;
        let mut service = frame.clone();
        service.window_id = 20685;
        service.pid = 900;
        let mut windows = vec![cover_window(11, 800, 0, 1.0, 0.0), frame, service];
        let recipient = |rows: &[WindowDescription], id| {
            panel_key_recipient_in(rows, 800, id, |pid| pid == 900)
        };
        assert_eq!(recipient(&windows, 20684), Some(900));
        assert_eq!(recipient(&windows, 11), None);
        assert_eq!(recipient(&windows, 20685), None);
        assert_eq!(
            panel_key_recipient_in(&windows, 800, 20684, |_| false),
            None
        );
        windows[2].bounds.x += 1.;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].bounds.x -= 1.;
        windows[2].layer = 0;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].layer = MODAL_PANEL_LAYER;
        let mut other = windows[2].clone();
        other.pid = 901;
        other.window_id = 20686;
        windows.push(other);
        assert_eq!(panel_key_recipient_in(&windows, 800, 20684, |_| true), None);
    }

    #[test]
    fn a_window_the_panel_service_shadows_is_an_open_save_panel() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let service = |pid| pid == SERVICE;
        let target = cover_window(1, APP, 0, 1.0, 0.0);
        let mut shadow = WindowDescription {
            app_name: "Open and Save Panel Service".into(),
            // WindowServer omits the on-screen flag on the panel service's shadow window.
            is_on_screen: false,
            ..cover_window(2, SERVICE, 0, 1.0, 0.0)
        };
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));

        // Raw descriptions keep non-layer-0 windows; a higher-layer panel service
        // shadow at the same bounds still fails closed.
        shadow.layer = MODAL_PANEL_LAYER;
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));
        shadow.layer = 0;

        // Same-PID siblings sharing the bounds do not mark the window as a panel.
        let same_pid = cover_window(3, APP, 0, 1.0, 0.0);
        assert!(!is_open_save_panel_in(&[same_pid], &target, service));

        // Unmatched bounds do not match and never probe `is_panel_service`.
        shadow.bounds.x += 1.0;
        let probed = std::cell::RefCell::new(Vec::new());
        assert!(!is_open_save_panel_in(&[shadow.clone()], &target, |pid| {
            probed.borrow_mut().push(pid);
            pid == SERVICE
        }));
        assert_eq!(probed.into_inner(), vec![APP]);

        // Other apps' windows of the same bounds do not match.
        shadow.bounds.x -= 1.0;
        shadow.pid = 30;
        assert!(!is_open_save_panel_in(&[shadow], &target, service));

        // The service's own window needs no shadow.
        let owned = WindowDescription {
            pid: SERVICE,
            ..target
        };
        assert!(is_open_save_panel_in(&[], &owned, service));
    }

    #[test]
    fn panel_sheet_is_the_focused_sheet_of_the_addressed_window() {
        use crate::ax::exact_target::AxWindowId;
        let plain = AxWindowId::window(50);
        let sheet = AxWindowId::sheet(60, 50);
        // A sheet answers to its parent, so keys addressed to the parent
        // while the sheet is focused belong to the sheet.
        assert_eq!(panel_sheet(sheet, Some(50), true), Some(60));
        assert_eq!(panel_sheet(sheet, None, true), Some(60));
        // Another window addressed: its keys are not the sheet's.
        assert_eq!(panel_sheet(sheet, Some(51), true), None);
        // An ordinary window skips the window-list read when sheet_only.
        assert_eq!(panel_sheet(plain, Some(50), true), None);
        assert_eq!(panel_sheet(plain, Some(50), false), Some(50));
    }

    #[test]
    fn panel_service_windows_are_found_even_when_not_on_screen() {
        // WindowServer lists the service's windows as off screen while its
        // panel is showing, so the lookup must not require is_on_screen.
        let frame = cover_window(1253, 800, 0, 1.0, 0.0);
        let mut service = frame.clone();
        service.window_id = 1251;
        service.pid = 900;
        service.is_on_screen = false;
        assert_eq!(
            panel_key_recipient_in(&[frame, service], 800, 1253, |pid| pid == 900),
            Some(900)
        );
    }

    #[test]
    fn panel_route_find_with_focused_reuses_cached_window_and_resolves_sheets() {
        use crate::ax::exact_target::AxWindowId;

        // Ordinary window (own == root) with sheet_only: skips both AX read and recipient scan.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::window(7)),
                || panic!("must reuse cached focused window"),
                |_| panic!("must not look up panel recipient for non-sheet"),
            ),
            None
        );

        // Sheet attached to window 7: skips AX read, resolves recipient.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::sheet(99, 7)),
                || panic!("must reuse cached focused sheet"),
                |sheet| {
                    assert_eq!(sheet, 99);
                    Some(500)
                },
            ),
            Some(PanelRoute {
                recipient: 500,
                sheet: 99,
            })
        );

        // Cache miss: falls back to live focused window reader.
        let mut reads = 0;
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                None,
                || {
                    reads += 1;
                    Some(AxWindowId::sheet(88, 7))
                },
                |_| Some(501),
            ),
            Some(PanelRoute {
                recipient: 501,
                sheet: 88,
            })
        );
        assert_eq!(reads, 1);
    }

    /// The measured roster of a sandboxed app showing a Save panel: the app's
    /// on-screen panel frame, the service's off-screen shadow of the same
    /// bounds, and another service window.
    fn save_panel_roster() -> (WindowDescription, Vec<WindowDescription>) {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let frame = sized(28052, APP, 775., 219., (370., 204.));
        let shadow = WindowDescription {
            is_on_screen: false,
            ..sized(28053, SERVICE, 775., 219., (370., 204.))
        };
        let other = WindowDescription {
            is_on_screen: false,
            ..sized(28059, SERVICE, 0., 580., (500., 500.))
        };
        (frame, vec![shadow, other])
    }

    #[test]
    fn is_open_save_panel_reads_only_the_service_windows() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let service = |pid| pid == SERVICE;
        let (frame, service_windows) = save_panel_roster();

        // A window the service owns needs no read at all.
        let owned = WindowDescription {
            pid: SERVICE,
            ..frame.clone()
        };
        assert!(is_open_save_panel_with(&owned, service, || panic!(
            "must not read windows for a service-owned window"
        )));

        // The app's frame is matched by the off-screen shadow.
        assert!(is_open_save_panel_with(&frame, service, || Some(
            service_windows.clone()
        )));

        // Another window of the same app is not a panel.
        let document = sized(28058, APP, 200., 448., (600., 432.));
        assert!(!is_open_save_panel_with(&document, service, || Some(
            service_windows.clone()
        )));

        // No service running: nothing to match.
        assert!(!is_open_save_panel_with(&frame, service, || Some(
            Vec::new()
        )));

        // Unknown services or unreadable service windows fail closed.
        assert!(is_open_save_panel_with(&document, service, || None));
    }

    #[test]
    fn panel_service_windows_are_listed_per_process_and_described_once() {
        const SERVICE: i32 = 20;
        const OTHER_SERVICE: i32 = 21;
        let (frame, service_windows) = save_panel_roster();
        let ids_of = |pid| match pid {
            SERVICE => Some(vec![28053, 28059]),
            OTHER_SERVICE => Some(vec![]),
            _ => None,
        };

        // No service running: nothing is listed or described.
        assert_eq!(
            panel_service_windows_with(
                Some(Vec::new()),
                |_| panic!("no service to list"),
                &[],
                |_| panic!("nothing to describe"),
            ),
            Some(Vec::new())
        );
        // Services without windows: nothing is described.
        assert_eq!(
            panel_service_windows_with(Some(vec![OTHER_SERVICE]), ids_of, &[1], |_| panic!(
                "nothing to describe"
            )),
            Some(Vec::new())
        );

        // Several services: one description lookup with every id and the
        // extras, sorted and deduplicated.
        let mut asked = None;
        let mut described = service_windows.clone();
        described.push(frame.clone());
        let found = panel_service_windows_with(
            Some(vec![SERVICE, OTHER_SERVICE]),
            ids_of,
            &[28052, 28053],
            |ids| {
                asked = Some(ids);
                Some(described.clone())
            },
        )
        .unwrap();
        assert_eq!(asked, Some(vec![28052, 28053, 28059]));
        assert_eq!(found.len(), 3);

        // An id now owned by another process is dropped unless asked for.
        let reused = sized(28059, 99, 0., 0., (10., 10.));
        let found = panel_service_windows_with(Some(vec![SERVICE]), ids_of, &[], |_| {
            Some(vec![service_windows[0].clone(), reused.clone()])
        })
        .unwrap();
        assert_eq!(found, vec![service_windows[0].clone()]);

        // Unknown services, an unreadable service, or a failed description
        // give no answer.
        assert_eq!(
            panel_service_windows_with(None, ids_of, &[], |_| panic!("not reached")),
            None
        );
        assert_eq!(
            panel_service_windows_with(Some(vec![SERVICE, 30]), ids_of, &[], |_| panic!(
                "not reached"
            )),
            None
        );
        assert_eq!(
            panel_service_windows_with(Some(vec![SERVICE]), ids_of, &[], |_| None),
            None
        );
    }

    #[test]
    fn panel_key_recipient_reads_the_full_list_only_without_service_windows() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let (frame, mut windows) = save_panel_roster();
        windows.push(frame.clone());

        // Service windows answer without the full list.
        assert_eq!(
            panel_key_recipient_with(
                || Some(windows.clone()),
                || panic!("must not read the full window list"),
                APP,
                frame.window_id,
                |pid| pid == SERVICE,
            ),
            Some(SERVICE)
        );
        // No service running: no recipient, and no full list.
        assert_eq!(
            panel_key_recipient_with(
                || Some(Vec::new()),
                || panic!("must not read the full window list"),
                APP,
                frame.window_id,
                |_| true,
            ),
            None
        );
        // Unreadable service windows: the full list still routes the keys.
        assert_eq!(
            panel_key_recipient_with(
                || None,
                || windows.clone(),
                APP,
                frame.window_id,
                |pid| pid == SERVICE,
            ),
            Some(SERVICE)
        );
    }

    #[test]
    fn panel_service_cache_and_current_user_pids_handle_reuse_ttl_and_growth() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService";

        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0,
            |_| Some((1, 2)),
            |_| Some(panel_path.into()),
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(1),
            |_| Some((1, 2)),
            |_| panic!("cache hit must skip proc_pidpath"),
        ));
        // PID reuse (different start stamp) re-probes immediately.
        assert!(!is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2),
            |_| Some((9, 9)),
            |_| Some("/usr/bin/true".into()),
        ));
        // Expired TTL re-probes.
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2) + PANEL_SERVICE_CACHE_TTL,
            |_| Some((9, 9)),
            |_| Some(panel_path.into()),
        ));

        // Sizing retry and fail-closed None on persistent overflow.
        let pid_size = std::mem::size_of::<i32>();
        let mut attempts = 0;
        let pids = current_user_pids_with(|buf| match buf {
            None => Some(pid_size * 2),
            Some(slice) => {
                attempts += 1;
                if attempts == 1 {
                    Some(std::mem::size_of_val(slice))
                } else {
                    slice[0] = 101;
                    slice[1] = 0;
                    slice[2] = 202;
                    Some(pid_size * 3)
                }
            }
        });
        assert_eq!(pids, Some(vec![101, 202]));
        assert_eq!(
            current_user_pids_with(|buf| match buf {
                None => Some(pid_size),
                Some(slice) => Some(std::mem::size_of_val(slice)),
            }),
            None
        );
    }
}
