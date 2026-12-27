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
    windows::{describe_window, on_current_space_for_description, WindowDescription, WindowOwner},
};
use cua_driver_core::{
    accessibility::{Frame, Node},
    background_input::{BackgroundAction, BackgroundTargetFacts},
    os_backend::{
        NativeFacts, NativeTree, RawTree, Refusal, RefusalCode, Renderer, ShotRead, ShotRequest,
        TreeCount, TreeScope, TreeSource, TreeWalk, Verified, WindowFacts, WindowId, WindowTarget,
    },
    walk_defaults::WalkLimits,
};
use std::time::{Duration, Instant};

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: WalkLimits = WalkLimits {
    max_elements: DEFAULT_MAX_ELEMENTS,
    max_depth: Some(DEFAULT_MAX_DEPTH),
};

/// A window that WindowServer listed for its process, as it was listed.
pub(crate) struct Window {
    target: WindowTarget,
    seen: WindowDescription,
    /// `None` when its Space can't be told, or it has none.
    on_current_space: Option<bool>,
}

impl Window {
    fn pid(&self) -> i32 {
        self.seen.pid
    }
}

impl Verified for Window {
    fn target(&self) -> WindowTarget {
        self.target
    }
}

/// `target` as WindowServer describes it now, if it still is what it names.
fn look_up(target: WindowTarget) -> Result<WindowDescription, Refusal> {
    let (pid, window) = (target.pid.0, target.window.0);
    let seen = u32::try_from(window).ok().and_then(describe_window);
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
    let seen = look_up(target)?;
    crate::events::adopt_observed_window(&seen);
    Ok(Window {
        target,
        on_current_space: on_current_space_for_description(&seen),
        seen,
    })
}

struct Rows {
    pid: i32,
    nodes: Vec<AXNode>,
}

impl NativeTree for Rows {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        Box::new(self.nodes.iter().map(AXNode::row))
    }

    fn focused(&self) -> Option<usize> {
        let focused = focused_element_of_pid(self.pid);
        let is_it = |node: &AXNode| node.element.is_some() && node.element == focused;
        self.nodes.iter().position(is_it)
    }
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
        nodes: Box::new(Rows {
            pid,
            nodes: tree.nodes,
        }),
    }
}

pub(crate) fn capture(window: &Window, request: ShotRequest) -> ShotRead {
    let off_space = window.on_current_space == Some(false);
    crate::capture::window(&window.seen, off_space, request)
}

pub(crate) fn facts(window: &Window) -> Result<WindowFacts, Refusal> {
    let now = look_up(window.target)?;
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

pub(crate) fn window_is_chromium(window: &Window) -> bool {
    is_chromium(window.pid())
}

fn is_chromium(pid: i32) -> bool {
    let identity = format!(
        "{} {}",
        apps::get_app_name_for_pid(pid).unwrap_or_default(),
        apps::bundle_id_for_pid(pid).unwrap_or_default()
    )
    .to_ascii_lowercase();
    let browser = |token: &str| {
        matches!(
            token,
            "chrome"
                | "chromium"
                | "brave"
                | "edge"
                | "vivaldi"
                | "opera"
                | "arc"
                | "thorium"
                | "iridium"
                | "yandex"
                | "helium"
        )
    };
    let mut tokens = identity.split(|ch: char| !ch.is_ascii_alphanumeric());
    tokens.any(browser)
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

fn own_renderer_app(pid: i32) -> bool {
    let bundle = apps::bundle_path_for_pid(pid);
    let frameworks = bundle.map(|bundle| bundle.join("Contents/Frameworks"));
    let entries = frameworks.and_then(|path| std::fs::read_dir(path).ok());
    let names = entries.into_iter().flatten().flatten();
    bundles_own_renderer(names.map(|entry| entry.file_name().to_string_lossy().into_owned()))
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
}
