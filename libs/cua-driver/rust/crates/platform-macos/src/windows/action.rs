// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What one action has read about windows.

use super::*;

/// Request-scoped, lazily captured front-to-back snapshot of every on-screen
/// window (`kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements`).
///
/// Shared across strictly contiguous pre-action checks inside a single tool
/// invocation (or seeded across a contiguous `list_windows` -> action boundary
/// via [`cached_on_screen_for_observed_pid`] while all observer fences match)
/// so each check avoids repeating `CGWindowListCopyWindowInfo`. Never reused
/// after any sleep, activation, or input dispatch.
#[derive(Clone, Default)]
pub(crate) struct OnScreenWindows {
    windows: Option<std::sync::Arc<[WindowDescription]>>,
    captured_at: Option<(u64, u64)>,
    fence: Option<Arc<OnScreenFence>>,
}

impl OnScreenWindows {
    pub(super) fn from_shared_fenced(
        windows: Arc<[WindowDescription]>,
        fence: Arc<OnScreenFence>,
    ) -> Self {
        Self {
            windows: Some(windows),
            captured_at: Some((fence.windows_epoch, fence.epoch)),
            fence: Some(fence),
        }
    }

    /// Wrap an on-screen window list together with the `(windows_epoch, epoch)`
    /// snapshot observed immediately before it was captured.
    #[cfg(test)]
    pub(crate) fn from_captured(windows: Vec<WindowDescription>, captured_at: (u64, u64)) -> Self {
        Self {
            windows: Some(std::sync::Arc::from(windows.into_boxed_slice())),
            captured_at: Some(captured_at),
            fence: None,
        }
    }

    /// Wrap an on-screen window list together with the current [`OnScreenFence`]
    /// for `snap` so cross-module tests can exercise fence-seeded snapshots.
    #[cfg(test)]
    pub(crate) fn from_captured_fenced_for_test(
        windows: Vec<WindowDescription>,
        snap: cua_driver_core::desktop_state::DesktopSnapshot,
    ) -> Self {
        Self::from_shared_fenced(
            std::sync::Arc::from(windows.into_boxed_slice()),
            Arc::new(current_on_screen_fence_for_snapshot(snap)),
        )
    }

    /// Return the captured slice without querying WindowServer.
    pub(crate) fn as_deref(&self) -> Option<&[WindowDescription]> {
        self.windows.as_deref()
    }

    /// Return the captured slice, invoking `capture` once if empty.
    pub(crate) fn get_or_capture_with(
        &mut self,
        capture: impl FnOnce() -> Vec<WindowDescription>,
    ) -> &[WindowDescription] {
        self.windows
            .get_or_insert_with(|| std::sync::Arc::from(capture().into_boxed_slice()))
    }

    /// Return the captured slice, querying WindowServer once if empty and
    /// stamping it with the `(windows_epoch, epoch)` snapshot read immediately
    /// beforehand.
    pub(crate) fn get_or_capture(&mut self) -> &[WindowDescription] {
        match self.get_or_capture_within(None) {
            crate::event_cache::Bounded::Ready(windows) => windows,
            crate::event_cache::Bounded::TimedOut => {
                unreachable!("unbounded on-screen capture cannot time out")
            }
        }
    }

    /// Like [`Self::get_or_capture`], returning [`Bounded::TimedOut`] when
    /// `deadline` is reached before a capture starts or while waiting on an
    /// in-flight scan leader.
    pub(crate) fn get_or_capture_within(
        &mut self,
        deadline: Option<std::time::Instant>,
    ) -> crate::event_cache::Bounded<&[WindowDescription]> {
        if self.windows.is_none() {
            let snap = cua_driver_core::desktop_state::desktop().snapshot();
            let crate::event_cache::Bounded::Ready(windows) =
                on_screen_descriptions_shared_within(deadline)
            else {
                return crate::event_cache::Bounded::TimedOut;
            };
            self.windows = Some(windows);
            self.captured_at = Some((snap.windows_epoch, snap.epoch));
            self.fence = None;
        }
        crate::event_cache::Bounded::Ready(self.windows.as_deref().unwrap_or(&[]))
    }

    /// Discard the captured snapshot when either `(windows_epoch, epoch)` has
    /// changed since it was captured or when no epoch stamp was recorded.
    pub(super) fn clear_if_stale(&mut self, current: (u64, u64)) {
        if self.captured_at != Some(current) {
            self.clear();
        }
    }

    pub(super) fn clear_if_stale_with_fence(
        &mut self,
        snap: cua_driver_core::desktop_state::DesktopSnapshot,
        fence_for_snapshot: impl FnOnce(
            cua_driver_core::desktop_state::DesktopSnapshot,
        ) -> OnScreenFence,
    ) {
        if self.windows.is_none() {
            return;
        }
        if !snap.connected {
            self.clear();
            return;
        }
        self.clear_if_stale((snap.windows_epoch, snap.epoch));
        if let Some(fence) = self.fence.as_deref() {
            if fence_for_snapshot(snap) != *fence {
                self.clear();
            }
        }
    }

    /// Discard the captured snapshot when `(windows_epoch, epoch)` no longer
    /// matches `snap`, or (when seeded from the observer-fenced cache) if
    /// `DesktopState` is disconnected or any [`OnScreenFence`] field changed.
    pub(crate) fn clear_if_stale_for_snapshot(
        &mut self,
        snap: cua_driver_core::desktop_state::DesktopSnapshot,
    ) {
        self.clear_if_stale_with_fence(snap, current_on_screen_fence_for_snapshot);
    }

    /// Discard any captured snapshot before a sleeping or mutating step.
    pub(crate) fn clear(&mut self) {
        self.windows = None;
        self.captured_at = None;
        self.fence = None;
    }
}

/// Observer-verified validity stamp for an intra-request `AXFocusedUIElement`
/// probe, requiring an attached `AXObserver` for `pid` with
/// `AXFocusedUIElementChanged` registered and unchanged epochs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusedElementStamp {
    pub(crate) pid: u32,
    pub(crate) observer_generation: u64,
    pub(crate) epoch: u64,
    pub(crate) focus_epoch: u64,
}

impl FocusedElementStamp {
    pub(crate) fn matches(
        self,
        pid: i32,
        connected: bool,
        epoch: u64,
        observer_state: Option<(u64, u64)>,
    ) -> bool {
        let Some((observer_generation, focus_epoch)) = observer_state else {
            return false;
        };
        connected
            && u32::try_from(pid).ok() == Some(self.pid)
            && self.epoch == epoch
            && self.observer_generation == observer_generation
            && self.focus_epoch == focus_epoch
    }
}

/// What one action has read about windows so far, so that the checks before it
/// (the pixel frame, the exact-target gate, popup occlusion, the key focus
/// guard and the change detector) read each fact once. It is cleared across
/// every step that sleeps or changes something, and never outlives the call.
#[derive(Clone, Default)]
pub(crate) struct ActionWindowSnapshot {
    descriptions: std::collections::HashMap<u32, Option<WindowDescription>>,
    front_process: Option<Option<i32>>,
    on_screen: OnScreenWindows,
    focused_window: Option<(crate::ax::exact_target::AxWindowId, u64)>,
    /// `(window_id, in_target_window, element_window, stamp)` captured from a
    /// single `AXFocusedUIElement` probe while `DesktopState` was connected and
    /// `AXFocusedUIElementChanged` was actively observed for the target pid.
    focused_element: Option<(
        u32,
        Option<crate::ax::bindings::Ax>,
        Option<u32>,
        FocusedElementStamp,
    )>,
}

impl ActionWindowSnapshot {
    /// Seed a freshly fetched `WindowDescription` into this request's snapshot.
    pub(crate) fn seed_window_description(&mut self, description: WindowDescription) {
        self.descriptions
            .insert(description.window_id, Some(description));
    }

    /// Return a previously cached description for `window_id` without issuing
    /// WindowServer IPC.
    ///
    /// Does not fall back to a fence-seeded `on_screen` snapshot (from
    /// `ON_SCREEN_CACHE`) so background exact-target gating keeps its
    /// geometry-observer-backed speculative verification, post-AX re-check,
    /// and retry-invalidation path.
    pub(crate) fn cached_window_description(&self, window_id: u32) -> Option<&WindowDescription> {
        if let Some(cached) = self.descriptions.get(&window_id) {
            return cached.as_ref();
        }
        if self.on_screen.fence.is_some() {
            return None;
        }
        self.on_screen
            .as_deref()?
            .iter()
            .find(|w| w.window_id == window_id && w.layer >= 0)
    }

    /// Return the cached `front_process_pid()` result without issuing IPC
    /// (`None` if not yet read; `Some(pid)` once read, even if `pid` was `None`).
    pub(crate) fn cached_front_process_pid(&self) -> Option<Option<i32>> {
        self.front_process
    }

    /// Read the frontmost process pid at most once per snapshot.
    pub(crate) fn front_process_pid_with(
        &mut self,
        fetch: impl FnOnce() -> Option<i32>,
    ) -> Option<i32> {
        *self.front_process.get_or_insert_with(fetch)
    }

    /// Return the prior frontmost pid for background focus restoration (honoring
    /// `DesktopMode::foreground()`), caching the read for downstream guards.
    pub(crate) fn prior_front(&mut self) -> Option<i32> {
        cua_driver_core::desktop_state::DesktopMode::prior(|| {
            self.front_process_pid_with(crate::apps::frontmost_pid)
        })
    }

    /// Seed a pre-captured `OnScreenWindows` snapshot into this request.
    pub(crate) fn seed_on_screen(&mut self, on_screen: OnScreenWindows) {
        self.on_screen = on_screen;
    }

    /// Discard the cached on-screen window list if either `windows_epoch` or
    /// `epoch` has advanced since it was captured, or (when seeded from the
    /// observer-fenced cache) if `DesktopState` disconnected or any fence field
    /// changed.
    pub(crate) fn invalidate_on_screen_if_epoch_changed(&mut self) {
        if self.on_screen.windows.is_none() {
            return;
        }
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.on_screen.clear_if_stale_for_snapshot(snap);
    }

    /// Seed the target application's `AXFocusedWindow` observed at `epoch`.
    pub(crate) fn seed_focused_window(
        &mut self,
        focused: Option<crate::ax::exact_target::AxWindowId>,
        epoch: u64,
    ) {
        self.focused_window = focused.map(|window| (window, epoch));
    }

    /// Return the cached `AXFocusedWindow` when the desktop observer is
    /// connected and `epoch` has not advanced since it was observed.
    pub(crate) fn cached_focused_window(&self) -> Option<crate::ax::exact_target::AxWindowId> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.cached_focused_window_at(snap.connected, snap.epoch)
    }

    /// Like [`Self::cached_focused_window`], returning the `DesktopState::epoch`
    /// it was observed at so blocking callers can re-validate it after hopping
    /// onto a worker thread.
    pub(crate) fn cached_focused_window_with_epoch(
        &self,
    ) -> Option<(crate::ax::exact_target::AxWindowId, u64)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.cached_focused_window_at(snap.connected, snap.epoch)
            .map(|window| (window, snap.epoch))
    }

    pub(crate) fn cached_focused_window_at(
        &self,
        connected: bool,
        epoch: u64,
    ) -> Option<crate::ax::exact_target::AxWindowId> {
        connected
            .then_some(self.focused_window)
            .flatten()
            .and_then(|(window, at)| (at == epoch).then_some(window))
    }

    /// Seed a focused-element probe for `window_id` observed under `stamp`.
    pub(crate) fn seed_focused_element(
        &mut self,
        window_id: u32,
        in_target_window: Option<crate::ax::bindings::Ax>,
        element_window: Option<u32>,
        stamp: FocusedElementStamp,
    ) {
        self.focused_element = Some((window_id, in_target_window, element_window, stamp));
    }

    /// Return the cached `(element_window, stamp)` probed for `window_id` when
    /// the desktop observer is connected and `pid`'s `AXFocusedUIElementChanged`
    /// observer state matches `stamp`.
    pub(crate) fn cached_focused_element_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<u32>, FocusedElementStamp)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let obs = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        self.cached_focused_element_window_at(pid, window_id, snap.connected, snap.epoch, obs)
    }

    pub(crate) fn cached_focused_element_window_at(
        &self,
        pid: i32,
        window_id: u32,
        connected: bool,
        epoch: u64,
        observer_state: Option<(u64, u64)>,
    ) -> Option<(Option<u32>, FocusedElementStamp)> {
        let (wid, _, element_window, stamp) = self.focused_element.as_ref()?;
        (*wid == window_id && stamp.matches(pid, connected, epoch, observer_state))
            .then_some((*element_window, *stamp))
    }

    /// Return the cached `(in_target_window, stamp)` probed for `window_id`
    /// when the desktop observer is connected and `pid`'s
    /// `AXFocusedUIElementChanged` observer state matches `stamp`.
    pub(crate) fn cached_focused_element_in_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<crate::ax::bindings::Ax>, FocusedElementStamp)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let obs = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        let (wid, element, _, stamp) = self.focused_element.as_ref()?;
        (*wid == window_id && stamp.matches(pid, snap.connected, snap.epoch, obs))
            .then(|| (element.clone(), *stamp))
    }

    /// Borrow the request-scoped lazy on-screen window list.
    pub(crate) fn on_screen(&self) -> &OnScreenWindows {
        &self.on_screen
    }

    /// Mutably borrow the request-scoped lazy on-screen window list.
    pub(crate) fn on_screen_mut(&mut self) -> &mut OnScreenWindows {
        &mut self.on_screen
    }

    /// Discard cached focus, frontmost, sole-window, and on-screen list state
    /// after a key-scope prime or activation, keeping already-fetched window
    /// geometry (`descriptions`) for downstream cursor placement.
    pub(crate) fn clear_focus_after_scope_mutation(&mut self) {
        self.front_process = None;
        self.on_screen.clear();
        self.focused_window = None;
        self.focused_element = None;
    }

    /// Discard cached state after a sleeping or mutating step (AX mutation,
    /// focus-without-raise activation, key-scope record post, or retry pause).
    pub(crate) fn invalidate_after_mutation(&mut self) {
        self.descriptions.clear();
        self.front_process = None;
        self.on_screen.clear();
        self.focused_window = None;
        self.focused_element = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::cover_window, *};

    #[test]
    fn on_screen_windows_captures_once_and_re_captures_after_clear() {
        let mut cache = OnScreenWindows::default();
        assert!(cache.as_deref().is_none());

        let mut calls = 0usize;
        let first_ptr = {
            let slice = cache.get_or_capture_with(|| {
                calls += 1;
                vec![cover_window(10, 42, 0, 1.0, 0.0)]
            });
            assert_eq!(slice.len(), 1);
            slice.as_ptr()
        };
        assert_eq!(calls, 1);

        let second_ptr = cache
            .get_or_capture_with(|| panic!("second read must reuse the cached snapshot"))
            .as_ptr();
        assert_eq!(first_ptr, second_ptr);
        assert_eq!(cache.as_deref().expect("cached").len(), 1);

        // Clearing before a mutating or sleeping step forces a fresh read.
        cache.clear();
        assert!(cache.as_deref().is_none());
        let refreshed = cache.get_or_capture_with(|| {
            calls += 1;
            vec![
                cover_window(10, 42, 0, 1.0, 0.0),
                cover_window(11, 42, 0, 1.0, 200.0),
            ]
        });
        assert_eq!(calls, 2);
        assert_eq!(refreshed.len(), 2);
    }

    #[test]
    fn action_window_snapshot_deduplicates_reads_and_clears_on_mutation() {
        let make = |window_id, pid, layer| WindowDescription {
            window_id,
            pid,
            app_name: "Safari".into(),
            title: "Start Page".into(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 800.0,
                height: 600.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut snap = ActionWindowSnapshot::default();
        assert_eq!(snap.cached_front_process_pid(), None);
        assert_eq!(snap.cached_window_description(42), None);

        // Front process is fetched once and cached for both Some and None.
        let mut front_calls = 0usize;
        assert_eq!(
            snap.front_process_pid_with(|| {
                front_calls += 1;
                Some(100)
            }),
            Some(100)
        );
        assert_eq!(
            snap.front_process_pid_with(|| panic!("front_process_pid must be cached")),
            Some(100)
        );
        assert_eq!(snap.cached_front_process_pid(), Some(Some(100)));
        assert_eq!(front_calls, 1);

        // Already-captured on-screen list answers for
        // layer >= 0; the wallpaper and the desktop icons are not windows.
        let _ = snap
            .on_screen_mut()
            .get_or_capture_with(|| vec![make(77, 200, 0), make(78, 200, -1)]);
        assert_eq!(snap.cached_window_description(77).map(|w| w.pid), Some(200));
        assert_eq!(snap.cached_window_description(78), None);

        // Mutation invalidates all cached fields, and None frontmost is cached too.
        snap.invalidate_after_mutation();
        assert_eq!(snap.cached_front_process_pid(), None);
        assert_eq!(snap.cached_window_description(42), None);
        assert!(snap.on_screen().as_deref().is_none());
        assert_eq!(snap.front_process_pid_with(|| None), None);
        assert_eq!(snap.cached_front_process_pid(), Some(None));
        assert_eq!(
            snap.front_process_pid_with(|| panic!("None frontmost must be cached")),
            None
        );
    }

    #[test]
    fn on_screen_windows_clears_when_epoch_advances() {
        let win = cover_window(10, 42, 0, 1.0, 0.0);
        let mut cache = OnScreenWindows::from_captured(vec![win.clone()], (3, 7));
        assert_eq!(cache.as_deref().map(<[_]>::len), Some(1));

        // Matching (windows_epoch, epoch) retains the snapshot.
        cache.clear_if_stale((3, 7));
        assert_eq!(cache.as_deref().map(<[_]>::len), Some(1));

        // Advancing windows_epoch clears the snapshot.
        cache.clear_if_stale((4, 7));
        assert!(cache.as_deref().is_none());

        // Advancing epoch alone also clears the snapshot.
        let mut cache = OnScreenWindows::from_captured(vec![win.clone()], (3, 7));
        cache.clear_if_stale((3, 8));
        assert!(cache.as_deref().is_none());

        // Unstamped snapshots (`captured_at == None`) are also cleared as unvalidated.
        let mut unstamped = OnScreenWindows::default();
        let _ = unstamped.get_or_capture_with(|| vec![win]);
        assert!(unstamped.as_deref().is_some());
        unstamped.clear_if_stale((3, 7));
        assert!(unstamped.as_deref().is_none());

        // Disconnected snapshot clears even unfenced captures so unchanged
        // epochs cannot pin a stale window list.
        let mut unfenced =
            OnScreenWindows::from_captured(vec![cover_window(10, 42, 0, 1.0, 0.0)], (3, 7));
        let disconnected = cua_driver_core::desktop_state::DesktopSnapshot {
            connected: false,
            windows_epoch: 3,
            epoch: 7,
            ..Default::default()
        };
        unfenced.clear_if_stale_for_snapshot(disconnected);
        assert!(unfenced.as_deref().is_none());
    }

    #[test]
    fn action_window_snapshot_focused_window_requires_connected_and_matching_epoch() {
        let focused = crate::ax::exact_target::AxWindowId::window(55);
        let mut snap = ActionWindowSnapshot::default();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);

        snap.seed_focused_window(Some(focused), 10);
        assert_eq!(snap.cached_focused_window_at(true, 10), Some(focused));
        assert_eq!(snap.cached_focused_window_at(false, 10), None);
        assert_eq!(snap.cached_focused_window_at(true, 11), None);

        snap.invalidate_after_mutation();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);
    }

    #[test]
    fn action_window_snapshot_tracks_focused_element_stamp_and_clears_on_mutation() {
        let mut snap = ActionWindowSnapshot::default();
        snap.seed_window_description(cover_window(7, 42, 0, 1.0, 0.0));
        snap.seed_focused_window(Some(crate::ax::exact_target::AxWindowId::window(7)), 10);
        let stamp = FocusedElementStamp {
            pid: 42,
            observer_generation: 3,
            epoch: 10,
            focus_epoch: 5,
        };
        snap.seed_focused_element(7, None, Some(7), stamp);

        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 5))),
            Some((Some(7), stamp))
        );
        assert_eq!(
            snap.cached_focused_element_window_at(43, 7, true, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 8, true, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, false, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 11, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, None),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((4, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 6))),
            None
        );

        // `clear_focus_after_scope_mutation` drops focus/on_screen but keeps geometry.
        snap.clear_focus_after_scope_mutation();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 5))),
            None
        );
        assert!(snap.cached_window_description(7).is_some());

        snap.invalidate_after_mutation();
        assert!(snap.cached_window_description(7).is_none());
    }
}
