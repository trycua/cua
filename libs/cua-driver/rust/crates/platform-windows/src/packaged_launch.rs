// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window discovery and bounded waiting for Windows packaged-app launches.
//!
//! Kept outside the Windows-only `win32` module so the selection rules and
//! polling loop can be tested on every host without a Win32 runtime.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

/// Top-level Win32 window class owned by `ApplicationFrameHost.exe` for framed
/// UWP apps.
pub(crate) const APPLICATION_FRAME_WINDOW_CLASS: &str = "ApplicationFrameWindow";

/// Child window class owned by a framed UWP app before (and after) reparenting
/// into an `ApplicationFrameWindow`.
pub(crate) const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";

/// Total fallback deadline for a packaged app's top-level window to appear
/// after `IApplicationActivationManager::ActivateApplication` returns.
pub(crate) const PACKAGED_WINDOW_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Poll interval when no desktop window-list notification wakes the waiter
/// sooner.
pub(crate) const PACKAGED_WINDOW_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Minimal top-level window view needed for packaged-launch selection.
pub(crate) trait LaunchWindow: Clone {
    fn hwnd(&self) -> u64;
    fn pid(&self) -> u32;
    fn is_on_screen(&self) -> bool;
}

/// Resolved window ownership for a packaged-app launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackagedLaunchMatch<W> {
    /// Process that owns the returned top-level HWND(s). For framed UWP apps
    /// this is `ApplicationFrameHost.exe`, which window tools validate against.
    pub owner_pid: u32,
    /// Hosted packaged-app process when `owner_pid` is a shared
    /// `ApplicationFrameHost.exe` frame (`hosted_pid != owner_pid`). `None`
    /// when `owner_pid` owns its windows directly.
    pub app_pid: Option<u32>,
    /// Matched window(s) in front-to-back z-order.
    pub windows: Vec<W>,
}

/// Outcome of a single packaged-launch poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PackagedPollOutcome<W> {
    /// A ready window was found; stop waiting immediately.
    Ready(PackagedLaunchMatch<W>),
    /// No ready window yet; keep waiting until the deadline, returning the
    /// latest `fallback` (if any) when the deadline expires.
    Pending {
        fallback: Option<PackagedLaunchMatch<W>>,
    },
}

/// Inputs describing one packaged-app launch wait.
pub(crate) struct PackagedPollRequest<'a> {
    /// PID returned by `ActivateApplication`, or `0` for brokered activations
    /// that do not report one.
    pub activated_pid: u32,
    /// Requested AUMID (`{PackageFamilyName}!{ApplicationId}`).
    pub aumid: &'a str,
    /// Top-level window HWNDs that already existed before activation started.
    pub pre_launch_hwnds: &'a HashSet<u64>,
}

/// Platform probes executed by [`poll_packaged_launch_once`].
pub(crate) trait PackagedPollOps<W> {
    /// Find an uncloaked, non-minimized `ApplicationFrameWindow` hosting a
    /// child owned by `app_pid`.
    fn resolve_host_frame(&mut self, app_pid: u32) -> Option<W>;
    /// List top-level visible, titled windows directly owned by `pid` in
    /// front-to-back z-order.
    fn list_pid_windows(&mut self, pid: u32) -> Vec<W>;
    /// List all top-level visible, titled windows in front-to-back z-order.
    fn list_all_windows(&mut self) -> Vec<W>;
    /// Return transitive descendant PIDs of `root_pid` (may include `root_pid`).
    fn descendant_pids(&mut self, root_pid: u32) -> Vec<u32>;
    /// Return the Win32 class name of `hwnd`, or empty if unavailable.
    fn window_class(&mut self, hwnd: u64) -> String;
    /// Return the hosted app PID when `host_pid` is the trusted system
    /// `ApplicationFrameHost.exe` and `frame_hwnd` hosts a `CoreWindow` child.
    fn hosted_app_pid(&mut self, host_pid: u32, frame_hwnd: u64) -> Option<u32>;
    /// Return the OS-attested AUMID of `pid`, or `None` for unpackaged or
    /// unreadable processes.
    fn process_aumid(&mut self, pid: u32) -> Option<String>;
    /// Return `true` only when `pid` is positively known to have exited.
    fn is_process_exited(&mut self, pid: u32) -> bool;
}

/// Whether `class_name` identifies a directly owned top-level window that can
/// end the packaged-launch wait (rather than a transient `CoreWindow`, an
/// unresolved class, or a host frame that must be matched via `hosted_app_pid`).
pub(crate) fn is_ready_direct_window_class(class_name: &str) -> bool {
    !matches!(
        class_name,
        "" | CORE_WINDOW_CLASS | APPLICATION_FRAME_WINDOW_CLASS
    )
}

struct CachedOps<'a, O> {
    ops: &'a mut O,
    classes: HashMap<u64, String>,
    hosted: HashMap<(u32, u64), Option<u32>>,
    aumids: HashMap<u32, Option<String>>,
    exited: HashMap<u32, bool>,
}

impl<'a, O> CachedOps<'a, O> {
    fn new(ops: &'a mut O) -> Self {
        Self {
            ops,
            classes: HashMap::new(),
            hosted: HashMap::new(),
            aumids: HashMap::new(),
            exited: HashMap::new(),
        }
    }

    fn window_class<W>(&mut self, hwnd: u64) -> &str
    where
        O: PackagedPollOps<W>,
    {
        self.classes
            .entry(hwnd)
            .or_insert_with(|| self.ops.window_class(hwnd))
            .as_str()
    }

    fn hosted_app_pid<W>(&mut self, host_pid: u32, frame_hwnd: u64) -> Option<u32>
    where
        O: PackagedPollOps<W>,
    {
        *self
            .hosted
            .entry((host_pid, frame_hwnd))
            .or_insert_with(|| self.ops.hosted_app_pid(host_pid, frame_hwnd))
    }

    fn process_aumid<W>(&mut self, pid: u32) -> Option<&str>
    where
        O: PackagedPollOps<W>,
    {
        self.aumids
            .entry(pid)
            .or_insert_with(|| self.ops.process_aumid(pid))
            .as_deref()
    }

    fn is_process_exited<W>(&mut self, pid: u32) -> bool
    where
        O: PackagedPollOps<W>,
    {
        *self
            .exited
            .entry(pid)
            .or_insert_with(|| self.ops.is_process_exited(pid))
    }
}

fn hosted_match<W: LaunchWindow>(frame: W, inner_pid: u32) -> PackagedLaunchMatch<W> {
    let owner_pid = frame.pid();
    PackagedLaunchMatch {
        owner_pid,
        app_pid: (owner_pid != inner_pid).then_some(inner_pid),
        windows: vec![frame],
    }
}

fn sibling_aumid_match<W: LaunchWindow, O: PackagedPollOps<W>>(
    cached: &mut CachedOps<'_, O>,
    window: &W,
    req: &PackagedPollRequest<'_>,
    descendants: &HashSet<u32>,
) -> Option<(u32, bool)> {
    if !window.is_on_screen() {
        return None;
    }
    let class = cached.window_class(window.hwnd());
    let (effective_pid, is_hosted) = if class == APPLICATION_FRAME_WINDOW_CLASS {
        (cached.hosted_app_pid(window.pid(), window.hwnd())?, true)
    } else if is_ready_direct_window_class(class) {
        (window.pid(), false)
    } else {
        return None;
    };
    if effective_pid == 0
        || effective_pid == req.activated_pid
        || descendants.contains(&effective_pid)
    {
        return None;
    }
    let matches_aumid = cached
        .process_aumid(effective_pid)
        .is_some_and(|aumid| aumid.eq_ignore_ascii_case(req.aumid));
    matches_aumid.then_some((effective_pid, is_hosted))
}

/// Evaluate one poll for a packaged-app launch in strict precedence order:
///
/// 1. Fast path for `activated_pid` (when non-zero): an on-screen hosting
///    `ApplicationFrameWindow`, then an on-screen directly owned window (not a
///    transient `CoreWindow`). Leaves the extended desktop/process scans untouched
///    on a hit.
/// 2. Transitive descendants of `activated_pid` (hosted frame, then direct).
/// 3. Brokered or single-instance sibling processes matching the requested
///    OS-attested AUMID (hosted via trusted `ApplicationFrameHost.exe` or
///    direct). Newly opened windows complete immediately; pre-existing windows
///    complete immediately once a non-zero `activated_pid` is known to have
///    exited, stay a deferred fallback until the deadline only for brokered
///    `activated_pid == 0` activations, and are never adopted while a non-zero
///    `activated_pid` is still alive so timeout keeps `activated_pid` instead
///    of hijacking an unrelated existing window.
pub(crate) fn poll_packaged_launch_once<W, O>(
    req: &PackagedPollRequest<'_>,
    ops: &mut O,
) -> PackagedPollOutcome<W>
where
    W: LaunchWindow,
    O: PackagedPollOps<W>,
{
    let mut cached = CachedOps::new(ops);
    let mut fallback: Option<PackagedLaunchMatch<W>> = None;

    if req.activated_pid != 0 {
        if let Some(frame) = cached.ops.resolve_host_frame(req.activated_pid) {
            if frame.is_on_screen() {
                return PackagedPollOutcome::Ready(hosted_match(frame, req.activated_pid));
            }
        }

        // A CoreWindow can still be waiting to be reparented into its frame.
        // Once a directly owned window is ready, keep the whole PID listing in
        // z-order, including minimized windows, just like the normal launch path.
        let direct = cached.ops.list_pid_windows(req.activated_pid);
        if !direct.is_empty() {
            if direct.iter().any(|w| {
                w.is_on_screen() && is_ready_direct_window_class(cached.window_class(w.hwnd()))
            }) {
                return PackagedPollOutcome::Ready(PackagedLaunchMatch {
                    owner_pid: req.activated_pid,
                    app_pid: None,
                    windows: direct,
                });
            }
            let ready_class: Vec<W> = direct
                .into_iter()
                .filter(|w| is_ready_direct_window_class(cached.window_class(w.hwnd())))
                .collect();
            if !ready_class.is_empty() {
                fallback = Some(PackagedLaunchMatch {
                    owner_pid: req.activated_pid,
                    app_pid: None,
                    windows: ready_class,
                });
            }
        }
    }

    let descendants: HashSet<u32> = if req.activated_pid != 0 {
        cached
            .ops
            .descendant_pids(req.activated_pid)
            .into_iter()
            .filter(|&pid| pid != 0 && pid != req.activated_pid)
            .collect()
    } else {
        HashSet::new()
    };

    if descendants.is_empty() && req.aumid.is_empty() {
        return PackagedPollOutcome::Pending { fallback };
    }

    let all_windows = cached.ops.list_all_windows();

    if !descendants.is_empty() {
        for window in &all_windows {
            if window.is_on_screen()
                && cached.window_class(window.hwnd()) == APPLICATION_FRAME_WINDOW_CLASS
            {
                if let Some(inner_pid) = cached.hosted_app_pid(window.pid(), window.hwnd()) {
                    if descendants.contains(&inner_pid) {
                        return PackagedPollOutcome::Ready(hosted_match(window.clone(), inner_pid));
                    }
                }
            }
        }

        let mut offscreen_descendant_pid: Option<u32> = None;
        for window in &all_windows {
            if !descendants.contains(&window.pid()) {
                continue;
            }
            if window.is_on_screen() {
                if is_ready_direct_window_class(cached.window_class(window.hwnd())) {
                    let owner_pid = window.pid();
                    let windows = all_windows
                        .iter()
                        .filter(|w| w.pid() == owner_pid)
                        .cloned()
                        .collect();
                    return PackagedPollOutcome::Ready(PackagedLaunchMatch {
                        owner_pid,
                        app_pid: None,
                        windows,
                    });
                }
            } else if fallback.is_none()
                && offscreen_descendant_pid.is_none()
                && is_ready_direct_window_class(cached.window_class(window.hwnd()))
            {
                offscreen_descendant_pid = Some(window.pid());
            }
        }

        if fallback.is_none() {
            if let Some(owner_pid) = offscreen_descendant_pid {
                let windows = all_windows
                    .iter()
                    .filter(|w| {
                        w.pid() == owner_pid
                            && is_ready_direct_window_class(cached.window_class(w.hwnd()))
                    })
                    .cloned()
                    .collect();
                fallback = Some(PackagedLaunchMatch {
                    owner_pid,
                    app_pid: None,
                    windows,
                });
            }
        }
    }

    if !req.aumid.is_empty() {
        // Check newly opened windows first so a new sibling window resolves
        // immediately without probing AUMIDs of unrelated pre-existing windows.
        for window in all_windows
            .iter()
            .filter(|w| !req.pre_launch_hwnds.contains(&w.hwnd()))
        {
            if let Some((effective_pid, is_hosted)) =
                sibling_aumid_match(&mut cached, window, req, &descendants)
            {
                if is_hosted {
                    return PackagedPollOutcome::Ready(hosted_match(window.clone(), effective_pid));
                }
                let owner_pid = window.pid();
                let windows = all_windows
                    .iter()
                    .filter(|w| w.pid() == owner_pid && !req.pre_launch_hwnds.contains(&w.hwnd()))
                    .cloned()
                    .collect();
                return PackagedPollOutcome::Ready(PackagedLaunchMatch {
                    owner_pid,
                    app_pid: None,
                    windows,
                });
            }
        }

        // When `activated_pid != 0`, only adopt a pre-existing sibling after
        // the activated process is positively known to have exited (single-
        // instance handoff). Keep it as a timeout fallback only for brokered
        // `activated_pid == 0` activations so a still-alive PID is never
        // hijacked by an existing user window.
        if !req.pre_launch_hwnds.is_empty()
            && ((req.activated_pid == 0 && fallback.is_none())
                || (req.activated_pid != 0 && cached.is_process_exited(req.activated_pid)))
        {
            for window in all_windows
                .iter()
                .filter(|w| req.pre_launch_hwnds.contains(&w.hwnd()))
            {
                if let Some((effective_pid, is_hosted)) =
                    sibling_aumid_match(&mut cached, window, req, &descendants)
                {
                    let existing = if is_hosted {
                        hosted_match(window.clone(), effective_pid)
                    } else {
                        let owner_pid = window.pid();
                        let windows = all_windows
                            .iter()
                            .filter(|w| w.pid() == owner_pid)
                            .cloned()
                            .collect();
                        PackagedLaunchMatch {
                            owner_pid,
                            app_pid: None,
                            windows,
                        }
                    };
                    if req.activated_pid != 0 {
                        return PackagedPollOutcome::Ready(existing);
                    }
                    fallback = Some(existing);
                    break;
                }
            }
        }
    }

    PackagedPollOutcome::Pending { fallback }
}

/// Poll until a packaged-app window is ready or `elapsed()` reaches `timeout`.
///
/// Always performs at least one poll, never sleeps past `timeout` or after the
/// final poll, clamps a zero `poll_interval` to 1 ms so callers cannot spin, and
/// returns only the most recent `fallback` on timeout so destroyed windows are
/// never surfaced.
pub(crate) async fn wait_for_packaged_launch<W, E, P, PFut, S, SFut>(
    timeout: Duration,
    poll_interval: Duration,
    mut elapsed: E,
    mut poll: P,
    mut wait: S,
) -> Option<PackagedLaunchMatch<W>>
where
    E: FnMut() -> Duration,
    P: FnMut() -> PFut,
    PFut: Future<Output = PackagedPollOutcome<W>>,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let step = poll_interval.max(Duration::from_millis(1));
    loop {
        let fallback = match poll().await {
            PackagedPollOutcome::Ready(matched) => return Some(matched),
            PackagedPollOutcome::Pending { fallback } => fallback,
        };
        let remaining = timeout.saturating_sub(elapsed());
        if remaining.is_zero() {
            return fallback;
        }
        wait(remaining.min(step)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const NOTEPAD_AUMID: &str = "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App";
    const CALC_AUMID: &str = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TestWindow {
        hwnd: u64,
        pid: u32,
        is_on_screen: bool,
    }

    impl LaunchWindow for TestWindow {
        fn hwnd(&self) -> u64 {
            self.hwnd
        }
        fn pid(&self) -> u32 {
            self.pid
        }
        fn is_on_screen(&self) -> bool {
            self.is_on_screen
        }
    }

    fn win(pid: u32, hwnd: u64) -> TestWindow {
        TestWindow {
            hwnd,
            pid,
            is_on_screen: true,
        }
    }

    fn offscreen(pid: u32, hwnd: u64) -> TestWindow {
        TestWindow {
            hwnd,
            pid,
            is_on_screen: false,
        }
    }

    #[derive(Default)]
    struct FakeOps {
        host_frames: HashMap<u32, TestWindow>,
        pid_windows: HashMap<u32, Vec<TestWindow>>,
        all_windows: Vec<TestWindow>,
        descendants: HashMap<u32, Vec<u32>>,
        classes: HashMap<u64, String>,
        hosted: HashMap<(u32, u64), u32>,
        aumids: HashMap<u32, String>,
        exited: HashSet<u32>,
        list_all_calls: usize,
        descendant_calls: usize,
        aumid_queries: Vec<u32>,
        exited_queries: Vec<u32>,
    }

    impl PackagedPollOps<TestWindow> for FakeOps {
        fn resolve_host_frame(&mut self, app_pid: u32) -> Option<TestWindow> {
            self.host_frames.get(&app_pid).cloned()
        }

        fn list_pid_windows(&mut self, pid: u32) -> Vec<TestWindow> {
            self.pid_windows.get(&pid).cloned().unwrap_or_default()
        }

        fn list_all_windows(&mut self) -> Vec<TestWindow> {
            self.list_all_calls += 1;
            self.all_windows.clone()
        }

        fn descendant_pids(&mut self, root_pid: u32) -> Vec<u32> {
            self.descendant_calls += 1;
            self.descendants
                .get(&root_pid)
                .cloned()
                .unwrap_or_else(|| vec![root_pid])
        }

        fn window_class(&mut self, hwnd: u64) -> String {
            self.classes
                .get(&hwnd)
                .cloned()
                .unwrap_or_else(|| "Notepad".to_owned())
        }

        fn hosted_app_pid(&mut self, host_pid: u32, frame_hwnd: u64) -> Option<u32> {
            self.hosted.get(&(host_pid, frame_hwnd)).copied()
        }

        fn process_aumid(&mut self, pid: u32) -> Option<String> {
            self.aumid_queries.push(pid);
            self.aumids.get(&pid).cloned()
        }

        fn is_process_exited(&mut self, pid: u32) -> bool {
            self.exited_queries.push(pid);
            self.exited.contains(&pid)
        }
    }

    #[test]
    fn packaged_desktop_windows_are_ready_on_first_poll_without_extended_scans() {
        let mut ops = FakeOps::default();
        ops.pid_windows
            .insert(42, vec![win(42, 10), offscreen(42, 11)]);
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 42,
            aumid: NOTEPAD_AUMID,
            pre_launch_hwnds: &pre,
        };

        let outcome = poll_packaged_launch_once(&req, &mut ops);
        assert_eq!(
            outcome,
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 42,
                app_pid: None,
                windows: vec![win(42, 10), offscreen(42, 11)],
            })
        );
        assert_eq!(ops.list_all_calls, 0);
        assert_eq!(ops.descendant_calls, 0);
        assert!(ops.aumid_queries.is_empty());
        assert!(ops.exited_queries.is_empty());
    }

    #[test]
    fn hosted_launch_reports_only_matching_frame_and_its_owner() {
        let mut ops = FakeOps::default();
        ops.host_frames.insert(42, win(77, 20));
        ops.pid_windows.insert(42, vec![win(42, 10)]);
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 42,
            aumid: CALC_AUMID,
            pre_launch_hwnds: &pre,
        };

        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 77,
                app_pid: Some(42),
                windows: vec![win(77, 20)],
            })
        );
        assert_eq!(ops.list_all_calls, 0);
    }

    #[test]
    fn transient_core_window_cloaked_frame_or_offscreen_window_does_not_end_wait() {
        let mut ops = FakeOps::default();
        ops.host_frames.insert(42, offscreen(77, 99));
        let direct = vec![win(42, 10), win(42, 11), win(42, 12), offscreen(42, 13)];
        ops.pid_windows.insert(42, direct);
        ops.classes.insert(10, CORE_WINDOW_CLASS.to_owned());
        ops.classes.insert(11, String::new());
        ops.classes
            .insert(12, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        ops.classes.insert(13, "Notepad".to_owned());
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 42,
            aumid: CALC_AUMID,
            pre_launch_hwnds: &pre,
        };

        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Pending {
                fallback: Some(PackagedLaunchMatch {
                    owner_pid: 42,
                    app_pid: None,
                    windows: vec![offscreen(42, 13)],
                }),
            }
        );
    }

    #[test]
    fn transient_internal_classes_are_excluded_from_fallback_and_do_not_shadow_descendant() {
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 42,
            aumid: CALC_AUMID,
            pre_launch_hwnds: &pre,
        };

        // Only transient/unready classes on activated_pid and an earlier descendant
        // must yield no fallback at all.
        let mut ops = FakeOps::default();
        ops.pid_windows
            .insert(42, vec![win(42, 10), offscreen(42, 11), win(42, 12)]);
        ops.descendants.insert(42, vec![42, 101, 102]);
        ops.all_windows = vec![win(101, 20), offscreen(101, 21), offscreen(101, 22)];
        ops.classes.insert(10, CORE_WINDOW_CLASS.to_owned());
        ops.classes.insert(11, String::new());
        ops.classes
            .insert(12, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        ops.classes.insert(20, CORE_WINDOW_CLASS.to_owned());
        ops.classes.insert(21, String::new());
        ops.classes
            .insert(22, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Pending { fallback: None }
        );

        // A valid minimized descendant window behind those stubs must not be
        // shadowed, and its own transient CoreWindow must be excluded too.
        ops.all_windows
            .extend([win(102, 30), offscreen(102, 31), offscreen(102, 32)]);
        ops.classes.insert(30, CORE_WINDOW_CLASS.to_owned());
        ops.classes.insert(31, "Notepad".to_owned());
        ops.classes
            .insert(32, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Pending {
                fallback: Some(PackagedLaunchMatch {
                    owner_pid: 102,
                    app_pid: None,
                    windows: vec![offscreen(102, 31)],
                }),
            }
        );
    }

    #[test]
    fn descendant_direct_and_hosted_windows_complete_immediately() {
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 100,
            aumid: NOTEPAD_AUMID,
            pre_launch_hwnds: &pre,
        };

        let mut direct_ops = FakeOps::default();
        direct_ops.descendants.insert(100, vec![100, 101]);
        direct_ops.all_windows = vec![win(101, 200), offscreen(101, 201)];
        assert_eq!(
            poll_packaged_launch_once(&req, &mut direct_ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 101,
                app_pid: None,
                windows: vec![win(101, 200), offscreen(101, 201)],
            })
        );

        let mut hosted_ops = FakeOps::default();
        hosted_ops.descendants.insert(100, vec![100, 102]);
        hosted_ops.all_windows = vec![win(50, 300), win(102, 301)];
        hosted_ops
            .classes
            .insert(300, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        hosted_ops.classes.insert(301, CORE_WINDOW_CLASS.to_owned());
        hosted_ops.hosted.insert((50, 300), 102);
        assert_eq!(
            poll_packaged_launch_once(&req, &mut hosted_ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 50,
                app_pid: Some(102),
                windows: vec![win(50, 300)],
            })
        );
    }

    #[test]
    fn new_same_aumid_sibling_direct_and_hosted_windows_resolve_immediately() {
        let pre = HashSet::from([1, 2]);
        let req = PackagedPollRequest {
            activated_pid: 100,
            aumid: &NOTEPAD_AUMID.to_ascii_lowercase(),
            pre_launch_hwnds: &pre,
        };

        // Pre-existing sibling window (2) and unrelated window (1) sit above
        // the newly opened window (3) in z-order.
        let mut direct_ops = FakeOps {
            all_windows: vec![win(999, 1), win(200, 2), win(200, 3)],
            ..Default::default()
        };
        direct_ops.aumids.insert(200, NOTEPAD_AUMID.to_owned());
        assert_eq!(
            poll_packaged_launch_once(&req, &mut direct_ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 200,
                app_pid: None,
                windows: vec![win(200, 3)],
            })
        );
        assert_eq!(
            direct_ops.aumid_queries,
            vec![200],
            "new-window pass must skip probing pre-existing unrelated windows"
        );

        let mut hosted_ops = FakeOps {
            all_windows: vec![win(50, 400)],
            ..Default::default()
        };
        hosted_ops
            .classes
            .insert(400, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        hosted_ops.hosted.insert((50, 400), 201);
        hosted_ops.aumids.insert(201, NOTEPAD_AUMID.to_owned());
        assert_eq!(
            poll_packaged_launch_once(&req, &mut hosted_ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 50,
                app_pid: Some(201),
                windows: vec![win(50, 400)],
            })
        );
    }

    #[test]
    fn brokered_zero_pid_activation_discovers_new_same_aumid_window() {
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 0,
            aumid: NOTEPAD_AUMID,
            pre_launch_hwnds: &pre,
        };
        let mut ops = FakeOps {
            all_windows: vec![win(305, 500)],
            ..Default::default()
        };
        ops.aumids.insert(305, NOTEPAD_AUMID.to_owned());

        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 305,
                app_pid: None,
                windows: vec![win(305, 500)],
            })
        );
        assert_eq!(ops.descendant_calls, 0);
    }

    #[test]
    fn pre_existing_sibling_waits_while_activated_pid_is_alive_and_resolves_once_exited() {
        let pre = HashSet::from([10]);
        let req = PackagedPollRequest {
            activated_pid: 200,
            aumid: NOTEPAD_AUMID,
            pre_launch_hwnds: &pre,
        };

        let mut ops = FakeOps {
            all_windows: vec![win(100, 10)],
            ..Default::default()
        };
        ops.aumids.insert(100, NOTEPAD_AUMID.to_owned());

        // Still alive: do not queue the pre-existing sibling as a fallback so a
        // slow multi-instance launch keeps pid 200 instead of hijacking pid 100.
        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Pending { fallback: None }
        );

        // If pid 200 opens its own window, prefer it over the pre-existing sibling.
        ops.pid_windows.insert(200, vec![win(200, 20)]);
        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 200,
                app_pid: None,
                windows: vec![win(200, 20)],
            })
        );
        ops.pid_windows.clear();

        // Once pid 200 exits after single-instance handoff, return immediately.
        ops.exited.insert(200);
        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                owner_pid: 100,
                app_pid: None,
                windows: vec![win(100, 10)],
            })
        );
    }

    #[test]
    fn sibling_matching_rejects_unpackaged_wrong_app_id_spoofed_frame_and_cloaked_windows() {
        let pre = HashSet::new();
        let req = PackagedPollRequest {
            activated_pid: 100,
            aumid: "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App",
            pre_launch_hwnds: &pre,
        };
        let mut ops = FakeOps {
            all_windows: vec![
                win(200, 1),       // unpackaged (no AUMID)
                win(201, 2),       // same package family, different AppId
                win(202, 3),       // spoofed ApplicationFrameWindow (hosted_app_pid == None)
                offscreen(203, 4), // cloaked/minimized same-AUMID sibling
            ],
            ..Default::default()
        };
        ops.aumids.insert(
            201,
            "Microsoft.WindowsNotepad_8wekyb3d8bbwe!Helper".to_owned(),
        );
        ops.classes
            .insert(3, APPLICATION_FRAME_WINDOW_CLASS.to_owned());
        ops.aumids.insert(202, NOTEPAD_AUMID.to_owned());
        ops.aumids.insert(203, NOTEPAD_AUMID.to_owned());

        assert_eq!(
            poll_packaged_launch_once(&req, &mut ops),
            PackagedPollOutcome::Pending { fallback: None }
        );
    }

    #[tokio::test]
    async fn waiter_returns_immediately_when_direct_or_brokered_window_appears() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let waits = Rc::new(RefCell::new(Vec::new()));
        let polls = Rc::new(Cell::new(0usize));

        let result = wait_for_packaged_launch(
            PACKAGED_WINDOW_WAIT_TIMEOUT,
            PACKAGED_WINDOW_POLL_INTERVAL,
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            {
                let clock = Rc::clone(&clock);
                let polls = Rc::clone(&polls);
                move || {
                    let count = polls.get() + 1;
                    polls.set(count);
                    let now = clock.get();
                    async move {
                        let pre = HashSet::new();
                        let req = PackagedPollRequest {
                            activated_pid: 200,
                            aumid: NOTEPAD_AUMID,
                            pre_launch_hwnds: &pre,
                        };
                        let mut ops = FakeOps::default();
                        // Brokered stub exited early at 50 ms; sibling window arrives at 150 ms.
                        if now >= Duration::from_millis(50) {
                            ops.exited.insert(200);
                        }
                        if now >= Duration::from_millis(150) {
                            ops.all_windows = vec![win(300, 42)];
                            ops.aumids.insert(300, NOTEPAD_AUMID.to_owned());
                        }
                        poll_packaged_launch_once(&req, &mut ops)
                    }
                }
            },
            {
                let clock = Rc::clone(&clock);
                let waits = Rc::clone(&waits);
                move |d| {
                    waits.borrow_mut().push(d);
                    clock.set(clock.get() + d);
                    async {}
                }
            },
        )
        .await;

        assert_eq!(
            result,
            Some(PackagedLaunchMatch {
                owner_pid: 300,
                app_pid: None,
                windows: vec![win(300, 42)],
            })
        );
        assert_eq!(polls.get(), 4);
        assert_eq!(clock.get(), Duration::from_millis(150));
        assert_eq!(waits.borrow().len(), 3);
    }

    #[tokio::test]
    async fn waiter_bounds_missing_window_with_no_trailing_sleep_and_caps_final_step() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let waits = Rc::new(RefCell::new(Vec::new()));
        let polls = Rc::new(Cell::new(0usize));

        let result: Option<PackagedLaunchMatch<TestWindow>> = wait_for_packaged_launch(
            Duration::from_millis(120),
            Duration::from_millis(50),
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            {
                let polls = Rc::clone(&polls);
                move || {
                    polls.set(polls.get() + 1);
                    async { PackagedPollOutcome::Pending { fallback: None } }
                }
            },
            {
                let clock = Rc::clone(&clock);
                let waits = Rc::clone(&waits);
                move |d| {
                    waits.borrow_mut().push(d);
                    clock.set(clock.get() + d);
                    async {}
                }
            },
        )
        .await;

        assert!(result.is_none());
        assert_eq!(
            *waits.borrow(),
            vec![
                Duration::from_millis(50),
                Duration::from_millis(50),
                Duration::from_millis(20),
            ]
        );
        assert_eq!(polls.get(), 4);
        assert_eq!(clock.get(), Duration::from_millis(120));
    }

    #[tokio::test]
    async fn waiter_handles_zero_timeout_and_zero_interval_without_spinning() {
        let waits = Rc::new(Cell::new(0usize));
        let polls = Rc::new(Cell::new(0usize));
        let out: Option<PackagedLaunchMatch<TestWindow>> = wait_for_packaged_launch(
            Duration::ZERO,
            Duration::from_millis(50),
            || Duration::ZERO,
            {
                let polls = Rc::clone(&polls);
                move || {
                    polls.set(polls.get() + 1);
                    async { PackagedPollOutcome::Pending { fallback: None } }
                }
            },
            {
                let waits = Rc::clone(&waits);
                move |_| {
                    waits.set(waits.get() + 1);
                    async {}
                }
            },
        )
        .await;
        assert!(out.is_none());
        assert_eq!((polls.get(), waits.get()), (1, 0));

        let clock = Rc::new(Cell::new(Duration::ZERO));
        let observed = Rc::new(RefCell::new(Vec::new()));
        let _: Option<PackagedLaunchMatch<TestWindow>> = wait_for_packaged_launch(
            Duration::from_millis(3),
            Duration::ZERO,
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            || async { PackagedPollOutcome::Pending { fallback: None } },
            {
                let clock = Rc::clone(&clock);
                let observed = Rc::clone(&observed);
                move |d| {
                    observed.borrow_mut().push(d);
                    clock.set(clock.get() + d);
                    async {}
                }
            },
        )
        .await;
        assert_eq!(
            *observed.borrow(),
            vec![
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
            ]
        );
    }

    #[tokio::test]
    async fn waiter_returns_latest_fallback_and_drops_stale_one_when_window_closes() {
        let step = Rc::new(Cell::new(0usize));
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let stale_cleared = wait_for_packaged_launch(
            Duration::from_millis(50),
            Duration::from_millis(50),
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            {
                let step = Rc::clone(&step);
                move || {
                    let current = step.get();
                    step.set(current + 1);
                    async move {
                        if current == 0 {
                            PackagedPollOutcome::Pending {
                                fallback: Some(PackagedLaunchMatch {
                                    owner_pid: 42,
                                    app_pid: None,
                                    windows: vec![offscreen(42, 7)],
                                }),
                            }
                        } else {
                            PackagedPollOutcome::Pending { fallback: None }
                        }
                    }
                }
            },
            {
                let clock = Rc::clone(&clock);
                move |d| {
                    clock.set(clock.get() + d);
                    async {}
                }
            },
        )
        .await;
        assert!(stale_cleared.is_none());

        let clock = Rc::new(Cell::new(Duration::ZERO));
        let kept = wait_for_packaged_launch(
            Duration::from_millis(50),
            Duration::from_millis(50),
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            || async {
                PackagedPollOutcome::Pending {
                    fallback: Some(PackagedLaunchMatch {
                        owner_pid: 42,
                        app_pid: None,
                        windows: vec![offscreen(42, 8)],
                    }),
                }
            },
            {
                let clock = Rc::clone(&clock);
                move |d| {
                    clock.set(clock.get() + d);
                    async {}
                }
            },
        )
        .await;
        assert_eq!(
            kept,
            Some(PackagedLaunchMatch {
                owner_pid: 42,
                app_pid: None,
                windows: vec![offscreen(42, 8)],
            })
        );
    }

    #[tokio::test]
    async fn waiter_does_not_hijack_alive_activated_pid_with_pre_existing_sibling() {
        let run = |activated_pid: u32, exited: bool| async move {
            let clock = Rc::new(Cell::new(Duration::ZERO));
            let polls = Rc::new(Cell::new(0usize));
            let matched = wait_for_packaged_launch(
                PACKAGED_WINDOW_WAIT_TIMEOUT,
                PACKAGED_WINDOW_POLL_INTERVAL,
                {
                    let clock = Rc::clone(&clock);
                    move || clock.get()
                },
                {
                    let polls = Rc::clone(&polls);
                    move || {
                        polls.set(polls.get() + 1);
                        async move {
                            let pre = HashSet::from([10]);
                            let req = PackagedPollRequest {
                                activated_pid,
                                aumid: NOTEPAD_AUMID,
                                pre_launch_hwnds: &pre,
                            };
                            let mut ops = FakeOps {
                                all_windows: vec![win(100, 10)],
                                ..Default::default()
                            };
                            ops.aumids.insert(100, NOTEPAD_AUMID.to_owned());
                            if exited {
                                ops.exited.insert(activated_pid);
                            }
                            poll_packaged_launch_once(&req, &mut ops)
                        }
                    }
                },
                {
                    let clock = Rc::clone(&clock);
                    move |d| {
                        clock.set(clock.get() + d);
                        async {}
                    }
                },
            )
            .await;
            (matched, polls.get(), clock.get())
        };

        // Non-zero alive PID: timeout returns None instead of adopting pid 100.
        let (alive_match, _, alive_elapsed) = run(200, false).await;
        assert_eq!(alive_match, None);
        assert_eq!(alive_elapsed, PACKAGED_WINDOW_WAIT_TIMEOUT);

        // Brokered zero PID: falls back to the pre-existing sibling at deadline.
        let expected = Some(PackagedLaunchMatch {
            owner_pid: 100,
            app_pid: None,
            windows: vec![win(100, 10)],
        });
        let (brokered_match, _, brokered_elapsed) = run(0, false).await;
        assert_eq!(brokered_match, expected);
        assert_eq!(brokered_elapsed, PACKAGED_WINDOW_WAIT_TIMEOUT);

        // Non-zero exited PID: completes immediately on single-instance handoff.
        let (exited_match, exited_polls, exited_elapsed) = run(200, true).await;
        assert_eq!(exited_match, expected);
        assert_eq!((exited_polls, exited_elapsed), (1, Duration::ZERO));
    }

    #[tokio::test]
    async fn waiter_completes_on_early_event_wake_before_full_poll_interval() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let matched = wait_for_packaged_launch(
            PACKAGED_WINDOW_WAIT_TIMEOUT,
            Duration::from_millis(50),
            {
                let clock = Rc::clone(&clock);
                move || clock.get()
            },
            {
                let clock = Rc::clone(&clock);
                move || {
                    let now = clock.get();
                    async move {
                        if now >= Duration::from_millis(12) {
                            PackagedPollOutcome::Ready(PackagedLaunchMatch {
                                owner_pid: 42,
                                app_pid: None,
                                windows: vec![win(42, 9)],
                            })
                        } else {
                            PackagedPollOutcome::Pending { fallback: None }
                        }
                    }
                }
            },
            {
                let clock = Rc::clone(&clock);
                move |_limit| {
                    clock.set(clock.get() + Duration::from_millis(12));
                    async {}
                }
            },
        )
        .await;

        assert_eq!(matched.map(|m| m.owner_pid), Some(42));
        assert_eq!(clock.get(), Duration::from_millis(12));
    }
}
