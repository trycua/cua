// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window read asks of Accessibility and WindowServer. Core orders the
//! questions, bounds them and words the answer.

use crate::{
    apps,
    ax::{
        bindings::{ax_error_name, focused_element_of_pid},
        enablement::{web_content_pending, web_content_seen},
        exact_target::gather_background_facts_within,
        popup_host::popup_host_window,
        snapshot::AxSnapshot,
        tree::{
            walk_tree_reaching, AXEnumerationSummary, AXNode, WalkPacing, DEFAULT_MAX_DEPTH,
            DEFAULT_MAX_ELEMENTS,
        },
        WindowScope,
    },
    windows::{
        describe_window_coalesced, invalidate_window_description, on_current_space_for_description,
        try_cached_preflight_window_owner, WindowDescription, WindowOwner,
    },
};
use cua_driver_core::{
    accessibility::Frame,
    background_input::{BackgroundAction, BackgroundTargetFacts},
    os::{
        NativeFacts, RawTree, Refusal, RefusalCode, Renderer, ShotRead, ShotRecorder, ShotRequest,
        TreeCount, TreeRows, TreeScope, TreeSource, TreeWalk, WindowFacts, WindowId, WindowTarget,
    },
    walk_defaults::WalkLimits,
};
use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: WalkLimits = WalkLimits {
    max_elements: DEFAULT_MAX_ELEMENTS,
    max_depth: Some(DEFAULT_MAX_DEPTH),
};

/// A window that WindowServer listed for its process, as it was listed.
pub(crate) struct Window {
    target: WindowTarget,
    seen: WindowDescription,
    /// When `seen` was read in [`verify`], used to validate request-scoped
    /// panel-classification prewarms.
    seen_at: Instant,
    /// `None` when its Space can't be told, or it has none.
    on_current_space: Option<bool>,
    /// Post-capture WindowServer description confirmed during [`capture`], so
    /// [`facts`] reuses it instead of repeating `describe_window`.
    captured: Mutex<Option<WindowDescription>>,
}

impl Window {
    fn pid(&self) -> i32 {
        self.seen.pid
    }
}

impl Window {
    pub(super) fn target(&self) -> WindowTarget {
        self.target
    }
}

/// `target` as WindowServer describes it now, if it still is what it names.
fn look_up(target: WindowTarget) -> Result<WindowDescription, Refusal> {
    let (pid, window) = (target.pid.0, target.window.0);
    let seen = u32::try_from(window)
        .ok()
        .and_then(describe_window_coalesced);
    let refused = match seen.filter(|seen| seen.pid > 0) {
        Some(seen) if seen.pid as u32 == pid => return Ok(seen),
        Some(seen) => Refusal::new(
            RefusalCode::WindowPidMismatch,
            format!(
                "window {window} belongs to {} (pid {})",
                seen.app_name, seen.pid
            ),
        ),
        None if i32::try_from(pid).is_ok_and(crate::os::window_target::process_exists) => {
            Refusal::new(
                RefusalCode::WindowNotFound,
                format!("window {window} does not exist"),
            )
        }
        None => Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window {window} does not exist, and pid {pid} is not running"),
        ),
    };
    Err(refused.target(pid, window))
}

pub(crate) fn verify(target: WindowTarget) -> Result<Window, Refusal> {
    crate::session::refresh_screen_lock_cache_if_expired();
    if let (Ok(pid), Ok(wid)) = (i32::try_from(target.pid.0), u32::try_from(target.window.0)) {
        if let Some((WindowOwner::SamePid, on_current_space, Some(seen))) =
            try_cached_preflight_window_owner(pid, wid)
        {
            let seen_at = Instant::now();
            crate::events::adopt_observed_window(&seen);
            crate::windows::prewarm_panel_classification(&seen, seen_at);
            return Ok(Window {
                target,
                seen,
                seen_at,
                on_current_space,
                captured: Mutex::new(None),
            });
        }
    }
    let seen = look_up(target)?;
    let seen_at = Instant::now();
    crate::events::adopt_observed_window(&seen);
    crate::windows::prewarm_panel_classification(&seen, seen_at);
    Ok(Window {
        target,
        on_current_space: on_current_space_for_description(&seen),
        seen,
        seen_at,
        captured: Mutex::new(None),
    })
}

impl From<AXEnumerationSummary> for TreeCount {
    fn from(seen: AXEnumerationSummary) -> Self {
        Self {
            children_count: seen.children_count,
            windows_count: seen.windows_count,
            union_count: seen.union_count,
            ax_window_count: seen.ax_window_count,
            mapped_window_count: seen.mapped_window_count,
        }
    }
}

pub(crate) fn walk(window: &Window, walk: &TreeWalk) -> RawTree<AxSnapshot> {
    let pid = window.pid();
    let mut tree = walk_tree_reaching(
        pid,
        Some((window.seen.window_id, WindowOwner::SamePid)),
        walk.query.as_deref(),
        walk.max_depth.unwrap_or(DEFAULT_MAX_DEPTH),
        walk.budget(),
        walk.every_row,
        WalkPacing::Interactive,
    );
    let matched = tree.window_scope == Some(WindowScope::Matched);
    let seen = tree.ax_enumeration.take().map(Into::into);
    let scope = match tree.window_scope {
        Some(WindowScope::Matched) => TreeScope::Matched,
        Some(WindowScope::AxUnresolved {
            ax_window_count,
            ax_windows_error,
        }) => TreeScope::Unresolved {
            windows: ax_window_count,
            error: ax_windows_error.map(|code| (code, ax_error_name(code))),
            seen,
        },
        // It closed as the walk began; the read after the walk says so.
        _ => TreeScope::Unresolved {
            windows: 0,
            error: None,
            seen,
        },
    };
    let page = tree.nodes.iter().any(AXNode::is_page_content);
    if page {
        web_content_seen(pid);
    }
    RawTree {
        snapshot: matched.then(|| AxSnapshot::from_nodes(&tree.nodes)),
        text: tree.text,
        walk: tree.walk,
        complete: !tree.truncated,
        page_pending: matched && !page && web_content_pending(pid),
        source: TreeSource::App {
            scope,
            launch_wait: Duration::from_millis(tree.launch_wait_ms),
        },
        nodes: TreeRows::new(tree.nodes, AXNode::row, move |nodes| {
            let focused = focused_element_of_pid(pid);
            nodes
                .iter()
                .position(|node| node.element.is_some() && node.element == focused)
        }),
    }
}

pub(crate) fn capture(window: &Window, request: ShotRequest) -> ShotRead {
    capture_recording(window, request, &ShotRecorder::noop())
}

pub(crate) fn capture_recording(
    window: &Window,
    request: ShotRequest,
    recorder: &ShotRecorder,
) -> ShotRead {
    *window.captured.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let off_space = window.on_current_space == Some(false);
    let (read, verified) = crate::capture::window_with_description(
        &window.seen,
        window.seen_at,
        off_space,
        request,
        recorder,
    );
    if read.shot.is_ok() {
        *window.captured.lock().unwrap_or_else(|e| e.into_inner()) = verified;
    }
    read
}

fn resolve_facts_description(
    target: WindowTarget,
    captured: Option<WindowDescription>,
    lookup_live: impl FnOnce(WindowTarget) -> Result<WindowDescription, Refusal>,
    invalidate: impl FnOnce(u32),
) -> Result<WindowDescription, Refusal> {
    if let Some(now) = captured.filter(|w| u64::from(w.window_id) == target.window.0 && w.pid > 0) {
        if now.pid as u32 == target.pid.0 {
            return Ok(now);
        }
        invalidate(now.window_id);
        return Err(Refusal::new(
            RefusalCode::WindowPidMismatch,
            format!(
                "window {} belongs to {} (pid {})",
                target.window.0, now.app_name, now.pid
            ),
        )
        .target(target.pid.0, target.window.0));
    }
    lookup_live(target)
}

pub(crate) fn facts(window: &Window) -> Result<WindowFacts, Refusal> {
    let captured = window
        .captured
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let now = resolve_facts_description(
        window.target,
        captured,
        look_up,
        invalidate_window_description,
    )?;
    crate::events::adopt_observed_window(&now);
    let bounds = &now.bounds;
    Ok(WindowFacts {
        frame: Some(Frame::Points([
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
        ])),
        scale: crate::capture::window_display_scale(&now),
        renderer: renderer(now.pid),
        app: now.app_name,
        title: now.title,
        native: NativeFacts::Macos {
            on_current_space: window.on_current_space,
        },
    })
}

/// What background keys to the window would find. `None` when that could not
/// be read in time.
pub(crate) fn background(
    window: &Window,
    deadline: Instant,
) -> Option<(BackgroundTargetFacts, BackgroundAction)> {
    let found = gather_background_facts_within(
        window.pid(),
        window.seen.window_id,
        None,
        true,
        true,
        Some(window.seen.clone()),
        Some(deadline),
        None,
        None,
    );
    let read =
        !found.lock_probe_timed_out && (found.ipc_stop.is_none() || found.facts.app_unresponsive);
    let action = crate::os::key_scope::window_keyboard_action(BackgroundAction::GenericKey);
    read.then_some((found.facts, action))
}

/// The window `window` is a popup of.
pub(crate) fn host(window: &Window) -> Option<WindowId> {
    let host = popup_host_window(window.pid(), window.seen.window_id)?;
    Some(WindowId(host.into()))
}

fn renderer(pid: i32) -> Renderer {
    if is_chromium(pid) {
        Renderer::Web
    } else if own_renderer_app(pid) {
        Renderer::Own
    } else {
        Renderer::System
    }
}

fn is_chromium(pid: i32) -> bool {
    crate::browser::platform::is_chromium(
        &apps::get_app_name_for_pid(pid).unwrap_or_default(),
        &apps::bundle_id_for_pid(pid).unwrap_or_default(),
    )
}

/// Frameworks of apps that draw themselves, which can stop painting while the window is hidden.
const OWN_RENDERER_FRAMEWORKS: &[&str] = &[
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "QtGui.framework",
    "libEGL.dylib",
];

fn bundles_own_renderer(frameworks: impl IntoIterator<Item = impl AsRef<str>>) -> bool {
    let mut names = frameworks.into_iter();
    names.any(|name| OWN_RENDERER_FRAMEWORKS.contains(&name.as_ref()))
}

fn own_renderer_cache() -> &'static Mutex<apps::ProcessMetadataCache<bool>> {
    static CACHE: OnceLock<Mutex<apps::ProcessMetadataCache<bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(apps::ProcessMetadataCache::new()))
}

fn own_renderer_app_live(pid: i32) -> Option<bool> {
    let bundle = apps::bundle_path_for_pid(pid)?;
    let entries = std::fs::read_dir(bundle.join("Contents/Frameworks")).ok();
    let names = entries.into_iter().flatten().flatten();
    Some(bundles_own_renderer(names.map(|entry| {
        entry.file_name().to_string_lossy().into_owned()
    })))
}

fn own_renderer_app_cached_with(
    cache: &Mutex<apps::ProcessMetadataCache<bool>>,
    pid: i32,
    read_stamp: impl Fn(i32) -> Option<(u64, u64)>,
    probe: impl FnOnce(i32) -> Option<bool>,
) -> bool {
    apps::ProcessMetadataCache::get_or_probe(cache, pid, read_stamp, probe).unwrap_or(false)
}

fn own_renderer_app(pid: i32) -> bool {
    own_renderer_app_cached_with(
        own_renderer_cache(),
        pid,
        crate::ax::enablement::process_start_stamp,
        own_renderer_app_live,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_angle_electron_cef_or_qt_marks_an_own_renderer() {
        for own in OWN_RENDERER_FRAMEWORKS {
            assert!(bundles_own_renderer(["Sparkle.framework", own]), "{own}");
        }
        assert!(!bundles_own_renderer(["Sparkle.framework"]));
        assert!(!bundles_own_renderer([""; 0]));
    }

    #[test]
    fn resolve_facts_description_reuses_post_capture_and_rejects_foreign_owner() {
        let target = WindowTarget::new(42, 10);
        let matching = crate::windows::fixture(10, 42, 0, [1.0, 2.0, 300.0, 200.0]);
        let reused = resolve_facts_description(
            target,
            Some(matching.clone()),
            |_| panic!("must reuse verified post-capture WindowDescription"),
            |_| panic!("matching owner must not invalidate cache"),
        )
        .expect("reused");
        assert_eq!(reused, matching);

        let foreign = crate::windows::fixture(10, 99, 0, [1.0, 2.0, 300.0, 200.0]);
        let mut invalidated = None;
        let err = resolve_facts_description(
            target,
            Some(foreign),
            |_| panic!("foreign owner must fail closed immediately"),
            |wid| invalidated = Some(wid),
        )
        .expect_err("foreign owner refused");
        assert_eq!(err.code(), "window_pid_mismatch");
        assert_eq!(invalidated, Some(10));

        let live = crate::windows::fixture(10, 42, 0, [3.0, 4.0, 500.0, 400.0]);
        let fetched = resolve_facts_description(target, None, |_| Ok(live.clone()), |_| {})
            .expect("live fallback");
        assert_eq!(fetched, live);
    }

    #[test]
    fn own_renderer_app_cache_tracks_pid_start_stamp_and_both_booleans() {
        let cache = Mutex::new(apps::ProcessMetadataCache::new());
        assert!(!own_renderer_app_cached_with(
            &cache,
            100,
            |_| Some((1, 1)),
            |_| Some(false),
        ));
        assert!(!own_renderer_app_cached_with(
            &cache,
            100,
            |_| Some((1, 1)),
            |_| panic!("cached false must not re-probe"),
        ));
        assert!(own_renderer_app_cached_with(
            &cache,
            100,
            |_| Some((2, 5)),
            |_| Some(true),
        ));
        assert!(own_renderer_app_cached_with(
            &cache,
            100,
            |_| Some((2, 5)),
            |_| panic!("cached true must not re-probe"),
        ));
        assert!(!own_renderer_app_cached_with(
            &cache,
            101,
            |_| None,
            |_| Some(false)
        ));
        assert!(own_renderer_app_cached_with(
            &cache,
            101,
            |_| None,
            |_| Some(true)
        ));
    }

    #[test]
    fn verify_uses_cached_preflight_without_windowserver_ipc() {
        // Observer installation and even refused clicks invalidate the process-wide
        // cache. Run this check with its own cache, keeping the real verify path.
        const CHILD: &str = "CUA_TEST_CACHED_PREFLIGHT";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("cached preflight verified"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // Layer-8 modal panel requires no Space query for cached preflight.
        let wid = 0x7FFF_0455;
        let desc = crate::windows::fixture(wid, 4242, 8, [10.0, 20.0, 320.0, 200.0]);
        crate::windows::record_window_description_for_test(desc.clone());
        crate::windows::reset_thread_ipc_counters_for_test();
        let before = Instant::now();
        let verified = verify(WindowTarget::new(4242, u64::from(wid))).expect("cached hit");
        let after = Instant::now();
        assert_eq!(crate::windows::thread_ipc_counters_for_test(), (0, 0));
        assert_eq!(verified.seen, desc);
        assert!(verified.seen_at >= before && verified.seen_at <= after);
        assert_eq!(verified.on_current_space, None);
        println!("cached preflight verified");
    }
}
