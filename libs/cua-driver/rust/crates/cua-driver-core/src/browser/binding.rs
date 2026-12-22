// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native-window ↔ CDP-target correlation (pure, side-effect free).
//!
//! The native entrypoint is `pid + window_id`. CDP exposes page targets
//! (tabs), each mappable to a CDP window via `Browser.getWindowForTarget`
//! + `Browser.getWindowBounds`. Correlation is unique-or-refuse:
//!
//! 1. Collapse page targets to one representative per proven CDP window;
//!    tabs are not independent native-window candidates.
//! 2. Filter candidates whose CDP window bounds match the native bounds
//!    within `tolerance` device pixels.
//! 3. Exactly one bounds match → **Exact** binding.
//! 4. Multiple distinct CDP windows can share maximized bounds. One unique
//!    active-tab title match disambiguates them. When several tabs match an
//!    elided native title ("head…tail"), the one tab whose title it elides
//!    wins; duplicate or absent title matches remain ambiguous. A complete
//!    native-window snapshot can additionally resolve them when every
//!    one-to-one window assignment maps the requested native window to the
//!    same CDP window.
//! 5. No bounds match → a unique title match degrades to **Heuristic**
//!    (read-only); otherwise **None**.

use super::types::{BindingQuality, NativeTitleShape, NativeWindowInfo, Rect};

/// One CDP page target with its resolved CDP window geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct CdpWindowCandidate {
    pub cdp_target_id: String,
    /// Absent only when an embedded Chromium endpoint does not implement
    /// Browser.getWindowForTarget. Core may use the bounded single-page /
    /// single-native-window fallback in that case.
    pub cdp_window_id: Option<i64>,
    pub title: String,
    pub url: String,
    pub bounds: Option<Rect>,
}

/// Outcome of correlating one native window against the CDP candidates.
#[derive(Debug, Clone, PartialEq)]
pub enum BindingOutcome {
    Bound {
        candidate: CdpWindowCandidate,
        quality: BindingQuality,
    },
    /// Multiple candidates survived; refuse rather than guess. Carries
    /// only the count so native CDP target ids never escape the core.
    Ambiguous(usize),
    /// Nothing correlates at all.
    None,
}

/// Select the bounded fallback for embedded Chromium endpoints that omit the
/// Browser window APIs. Exactness comes from two independent cardinality
/// proofs: one CDP page and exactly one native window for the endpoint owner.
pub fn embedded_single_page_candidate(
    candidates: &[CdpWindowCandidate],
    is_only_exact_native_window: Option<bool>,
) -> Option<CdpWindowCandidate> {
    let candidate = candidates.first()?;
    (candidates.len() == 1
        && candidate.cdp_window_id.is_none()
        && candidate.bounds.is_none()
        && is_only_exact_native_window == Some(true))
    .then(|| candidate.clone())
}

/// Select the only CDP window when the platform independently attests that the
/// endpoint owner has exactly one native window. This remains exact when a
/// tiling compositor overrides Chromium's requested bounds: one owned native
/// window and one owned CDP window form a proven one-to-one mapping.
pub fn cardinality_exact_candidate(
    native_title: &str,
    title_shape: NativeTitleShape,
    candidates: &[CdpWindowCandidate],
    is_only_exact_native_window: Option<bool>,
) -> Option<CdpWindowCandidate> {
    if is_only_exact_native_window != Some(true) {
        return None;
    }
    if let Some(candidate) = embedded_single_page_candidate(candidates, Some(true)) {
        return Some(candidate);
    }
    let representatives = window_representatives(native_title, title_shape, candidates);
    (representatives.len() == 1 && representatives[0].cdp_window_id.is_some())
        .then(|| representatives[0].clone())
}

/// Whether the native window title plausibly displays this tab's title.
/// Browsers render "<tab title> - <product>", so containment (not
/// equality) is the tie-break; empty tab titles never match. A long tab
/// title reaches the native window elided in the middle (Chromium on macOS:
/// "Linux for M4 Macs with Vulkan 1…ty Linux Release | Hacker News"), and
/// then matches when it starts with the part before the ellipsis and ends
/// with the part after it.
fn title_matches(native_title: &str, title_shape: NativeTitleShape, candidate_title: &str) -> bool {
    if candidate_title.is_empty() {
        return false;
    }
    if title_shape != NativeTitleShape::ProfilePrefixedTruncated {
        return native_title.contains(candidate_title)
            || elided_title_matches(native_title, candidate_title);
    }
    // Dia shows "<profile>: <tab title>", so the remainder after the profile
    // prefix must be the tab title exactly: a tab titled like the profile, the
    // whole native title, or any part of the remainder does not match. A
    // remainder cut short with an ellipsis may instead start the tab title;
    // the 8-character floor keeps a near-empty one from matching every tab,
    // and duplicate hits still stay ambiguous upstream.
    let trimmed = native_title.trim_end();
    let remainder = trimmed.split_once(": ").map_or(trimmed, |(_, rest)| rest);
    if remainder == candidate_title {
        return true;
    }
    remainder.strip_suffix('…').is_some_and(|visible| {
        visible.chars().count() >= MIN_ELIDED_PART_CHARS && candidate_title.starts_with(visible)
    })
}

/// Shortest kept head or tail for an elided match: a weaker match than
/// containment, so a few characters on either side are not enough.
const MIN_ELIDED_PART_CHARS: usize = 8;

/// Whether this tab is the one an elided native title shows. An elided
/// title ("head…tail") comes only from a title too long to show whole, so a
/// tab that merely appears inside it ("Hacker News") cannot be the selected
/// one. Titles without an ellipsis never match here.
fn elided_title_matches(native_title: &str, candidate_title: &str) -> bool {
    let mut parts = native_title.split('\u{2026}');
    let (Some(head), Some(tail), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    head.chars().count() >= MIN_ELIDED_PART_CHARS
        && tail.chars().count() >= MIN_ELIDED_PART_CHARS
        && candidate_title.len() > head.len() + tail.len()
        && candidate_title.starts_with(head)
        && candidate_title.ends_with(tail)
}

/// One title match among several: the only one that the elided native title
/// shows. Several such matches, or none, prove nothing.
fn unique_title_hit<'a, T>(
    native_title: &str,
    hits: &[&'a T],
    title: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    match hits {
        [hit] => Some(*hit),
        _ => {
            let mut full = hits
                .iter()
                .filter(|hit| elided_title_matches(native_title, title(hit)));
            match (full.next(), full.next()) {
                (Some(hit), None) => Some(*hit),
                _ => None,
            }
        }
    }
}

/// Prove the selected page in one already-correlated browser window without
/// activating a target, from the native window title: a unique title match is
/// proof; duplicate, empty, absent, or substring-colliding titles prove
/// nothing here, and the engine then asks the browser's tab strip where it
/// says which tab is selected (`tab` targets' `embedderData.tabActive`), or
/// leaves the selection unknown. A window title that, for a moment, still
/// uniquely holds another tab's title names that tab. Embedded single-page
/// endpoints are selected by cardinality.
pub fn selected_tab_target_id<'a>(
    native_title: &str,
    title_shape: NativeTitleShape,
    candidates: &'a [CdpWindowCandidate],
    cdp_window_id: Option<i64>,
) -> Option<&'a str> {
    let tabs = candidates
        .iter()
        .filter(|candidate| match cdp_window_id {
            Some(window_id) => candidate.cdp_window_id == Some(window_id),
            None => candidate.cdp_window_id.is_none(),
        })
        .collect::<Vec<_>>();

    if cdp_window_id.is_none() {
        return (tabs.len() == 1).then(|| tabs[0].cdp_target_id.as_str());
    }

    let title_hits = tabs
        .into_iter()
        .filter(|candidate| title_matches(native_title, title_shape, &candidate.title))
        .collect::<Vec<_>>();
    unique_title_hit(native_title, &title_hits, |c| &c.title).map(|c| c.cdp_target_id.as_str())
}

/// Reduce page targets to one representative per proven CDP window.
/// The representative prefers a tab title displayed by the native
/// window, but its target id is only a handle for the selected window;
/// the engine retains every original page target as a tab capability.
/// Candidates without a CDP window id remain independent because they
/// cannot prove they share a native surface.
fn window_representatives(
    native_title: &str,
    title_shape: NativeTitleShape,
    candidates: &[CdpWindowCandidate],
) -> Vec<CdpWindowCandidate> {
    let mut representatives: Vec<CdpWindowCandidate> = Vec::new();
    for candidate in candidates {
        let Some(window_id) = candidate.cdp_window_id else {
            representatives.push(candidate.clone());
            continue;
        };
        match representatives
            .iter_mut()
            .find(|existing| existing.cdp_window_id == Some(window_id))
        {
            Some(existing)
                if (!title_matches(native_title, title_shape, &existing.title)
                    && title_matches(native_title, title_shape, &candidate.title))
                    || (!elided_title_matches(native_title, &existing.title)
                        && elided_title_matches(native_title, &candidate.title)) =>
            {
                *existing = candidate.clone();
            }
            Some(_) => {}
            None => representatives.push(candidate.clone()),
        }
    }
    representatives
}

/// The CDP windows whose bounds match the native window's, when its geometry is exact.
fn bounds_matches<'a>(
    native: &NativeWindowInfo,
    representatives: &'a [CdpWindowCandidate],
    tolerance: f64,
) -> Vec<&'a CdpWindowCandidate> {
    if !native.geometry_exact {
        return Vec::new();
    }
    representatives
        .iter()
        .filter(|c| {
            c.bounds
                .is_some_and(|bounds| bounds.approx_eq(&native.bounds, tolerance))
        })
        .collect()
}

/// Whether several CDP windows match the native window's bounds, so that an exact bind chose among them by title
/// alone, and may have chosen another window whose tabs hold the title the native window showed a moment ago.
pub fn title_broke_a_bounds_tie(
    native: &NativeWindowInfo,
    candidates: &[CdpWindowCandidate],
    tolerance: f64,
) -> bool {
    let representatives = window_representatives(&native.title, native.title_shape, candidates);
    bounds_matches(native, &representatives, tolerance).len() > 1
}

/// Correlate `native` against `candidates` with unique-or-refuse
/// semantics. `tolerance` is in device pixels (see [`Rect::approx_eq`]).
pub fn correlate(
    native: &NativeWindowInfo,
    candidates: &[CdpWindowCandidate],
    tolerance: f64,
) -> BindingOutcome {
    let candidates = window_representatives(&native.title, native.title_shape, candidates);
    let bounds_matches = bounds_matches(native, &candidates, tolerance);

    match bounds_matches.len() {
        1 if bounds_matches[0].cdp_window_id.is_some() => BindingOutcome::Bound {
            candidate: bounds_matches[0].clone(),
            quality: BindingQuality::Exact,
        },
        1 => BindingOutcome::None,
        0 => {
            // No geometric evidence — title-only fallback is heuristic
            // and therefore read-only downstream.
            let title_hits: Vec<&CdpWindowCandidate> = candidates
                .iter()
                .filter(|c| title_matches(&native.title, native.title_shape, &c.title))
                .collect();
            match unique_title_hit(&native.title, &title_hits, |c| &c.title) {
                Some(hit) => BindingOutcome::Bound {
                    candidate: hit.clone(),
                    quality: BindingQuality::Heuristic,
                },
                None if title_hits.len() > 1 => BindingOutcome::Ambiguous(title_hits.len()),
                None => BindingOutcome::None,
            }
        }
        _ => {
            let title_hits = bounds_matches
                .iter()
                .copied()
                .filter(|candidate| {
                    title_matches(&native.title, native.title_shape, &candidate.title)
                })
                .collect::<Vec<_>>();
            match unique_title_hit(&native.title, &title_hits, |c| &c.title) {
                Some(candidate) if candidate.cdp_window_id.is_some() => BindingOutcome::Bound {
                    candidate: candidate.clone(),
                    quality: BindingQuality::Exact,
                },
                _ => BindingOutcome::Ambiguous(bounds_matches.len()),
            }
        }
    }
}

/// Resolve an otherwise ambiguous window using a complete native-window
/// snapshot. Unsupported platforms retain the original unique-or-refuse result.
pub fn correlate_with_native_windows(
    native: &NativeWindowInfo,
    candidates: &[CdpWindowCandidate],
    windows: &[NativeWindowInfo],
    tolerance: f64,
) -> BindingOutcome {
    let original = correlate(native, candidates, tolerance);
    if !matches!(original, BindingOutcome::Ambiguous(_)) {
        return original;
    }
    // Bound the matching work; missing or excessive evidence cannot improve
    // a refusal. A native surface and a CDP window must form a bijection.
    if windows.is_empty() || windows.len() > 32 || !native.geometry_exact {
        return original;
    }
    let mut window_ids = Vec::new();
    let mut geometries = std::collections::HashMap::new();
    for candidate in candidates {
        let Some(id) = candidate.cdp_window_id else {
            return original;
        };
        let Some(bounds) = candidate.bounds else {
            return original;
        };
        if geometries
            .insert(id, bounds)
            .is_some_and(|previous| previous != bounds)
        {
            // The window moved during collection; mixing tab geometries can
            // manufacture a unique mapping that no single snapshot proves.
            return original;
        }
        if !window_ids.contains(&id) {
            window_ids.push(id);
        }
    }
    if window_ids.len() != windows.len() {
        return original;
    }
    let mut native_ids = std::collections::HashSet::new();
    if windows.iter().any(|window| {
        window.pid != native.pid
            || window.ownership.owner_pid != native.pid
            || !window.geometry_exact
            || !native_ids.insert(window.window_id)
    }) {
        return original;
    }
    let Some(requested) = windows.iter().position(|window| {
        window.window_id == native.window_id
            && window.title == native.title
            && window.bounds == native.bounds
    }) else {
        return original;
    };
    let edges = windows
        .iter()
        .map(|window| {
            window_ids
                .iter()
                .enumerate()
                .filter_map(|(index, id)| {
                    candidates
                        .iter()
                        .any(|candidate| {
                            candidate.cdp_window_id == Some(*id)
                                && candidate.bounds.is_some_and(|bounds| {
                                    bounds.approx_eq(&window.bounds, tolerance)
                                })
                                && title_matches(
                                    &window.title,
                                    window.title_shape,
                                    &candidate.title,
                                )
                        })
                        .then_some(index)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let Some(matching) = window_matching(&edges, None) else {
        return original;
    };
    let selected = matching[requested];
    // If a complete mapping still exists without this edge, the requested
    // window has another possible owner. Do not let target order decide.
    if window_matching(&edges, Some((requested, selected))).is_some() {
        return original;
    }
    let representative = window_representatives(&native.title, native.title_shape, candidates)
        .into_iter()
        .find(|candidate| candidate.cdp_window_id == Some(window_ids[selected]));
    match representative {
        Some(candidate) => BindingOutcome::Bound {
            candidate,
            quality: BindingQuality::Exact,
        },
        None => original,
    }
}

/// Why a native window and its bound CDP window no longer correlate, so a
/// refusal can name the cause and what fixes it instead of one generic line.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrelationLoss {
    /// Stable machine-readable cause, reported as `detail.cause`.
    pub cause: &'static str,
    /// What the caller can do about it.
    pub hint: &'static str,
}

/// The native window is a thumbnail: both sides are smaller than the
/// browser's own frame for it, as in the macOS Stage Manager strip.
pub const LOSS_NATIVE_WINDOW_THUMBNAIL: &str = "native_window_thumbnail";
/// The native frame equals another browser window's frame, not the bound one.
pub const LOSS_FRAME_SHARED: &str = "frame_shared_with_another_window";
/// Several browser windows share the native frame and the titles cannot pick one.
pub const LOSS_FRAMES_SHARED: &str = "windows_share_frame";
/// No frame matched and several browser windows hold a tab whose title the
/// native window shows.
pub const LOSS_TITLES_AMBIGUOUS: &str = "titles_ambiguous";
/// The native frame differs from the bound browser window's frame.
pub const LOSS_FRAME_MOVED: &str = "native_frame_differs";
/// The platform cannot attest the native window's geometry.
pub const LOSS_NATIVE_GEOMETRY_INEXACT: &str = "native_geometry_inexact";
/// The browser no longer reports bounds for the bound window.
pub const LOSS_CDP_BOUNDS_UNAVAILABLE: &str = "cdp_bounds_unavailable";

const THUMBNAIL_HINT: &str = "the native window is shown smaller than the browser's own frame \
     for it, as when the macOS Stage Manager moves it into its strip; bring the window back \
     to the stage (or restore it to full size), then retry";

/// Whether `native` is smaller than `cdp` on both sides by more than
/// `tolerance`: a thumbnail of the window rather than the window itself.
fn is_thumbnail_of(native: &Rect, cdp: &Rect, tolerance: f64) -> bool {
    native.width + tolerance < cdp.width && native.height + tolerance < cdp.height
}

/// Classify why a bound window lost its geometric correlation. `bound` is the
/// browser's current frame for the bound CDP window; `candidates` are every
/// live page target, used to tell a frame shared with another window apart
/// from a moved or shrunk one.
pub fn diagnose_correlation_loss(
    native: &NativeWindowInfo,
    bound_window_id: Option<i64>,
    bound: Option<Rect>,
    candidates: &[CdpWindowCandidate],
    tolerance: f64,
) -> CorrelationLoss {
    if !native.geometry_exact {
        return CorrelationLoss {
            cause: LOSS_NATIVE_GEOMETRY_INEXACT,
            hint: "the platform cannot attest this window's geometry right now; retry, \
                   or bind the window again",
        };
    }
    let Some(bound) = bound else {
        return CorrelationLoss {
            cause: LOSS_CDP_BOUNDS_UNAVAILABLE,
            hint: "the browser no longer reports this window's bounds; bind the window again",
        };
    };
    if is_thumbnail_of(&native.bounds, &bound, tolerance) {
        return CorrelationLoss {
            cause: LOSS_NATIVE_WINDOW_THUMBNAIL,
            hint: THUMBNAIL_HINT,
        };
    }
    let shared = candidates.iter().any(|candidate| {
        candidate.cdp_window_id.is_some()
            && candidate.cdp_window_id != bound_window_id
            && candidate
                .bounds
                .is_some_and(|bounds| bounds.approx_eq(&native.bounds, tolerance))
    });
    if shared {
        return CorrelationLoss {
            cause: LOSS_FRAME_SHARED,
            hint: "another browser window now has this window's frame; move or resize one \
                   of them so each has its own frame, or close the extra window, then bind again",
        };
    }
    CorrelationLoss {
        cause: LOSS_FRAME_MOVED,
        hint: "the window was moved or resized and the browser's own frame for it no longer \
               matches; retry once it settles, or bind the window again",
    }
}

/// Classify a bind that found no correlating CDP window: a native thumbnail
/// smaller than every browser window is the Stage Manager strip case.
pub fn diagnose_unbound_window(
    native: &NativeWindowInfo,
    candidates: &[CdpWindowCandidate],
    tolerance: f64,
) -> Option<CorrelationLoss> {
    let mut bounds = candidates
        .iter()
        .filter_map(|candidate| candidate.bounds)
        .peekable();
    bounds.peek()?;
    (native.geometry_exact
        && bounds.all(|bounds| is_thumbnail_of(&native.bounds, &bounds, tolerance)))
    .then_some(CorrelationLoss {
        cause: LOSS_NATIVE_WINDOW_THUMBNAIL,
        hint: THUMBNAIL_HINT,
    })
}

/// Classify an ambiguous bind. [`correlate`] is ambiguous either because
/// several browser windows share the native frame, or because no frame matched
/// and the title fallback found several windows; only the first is a shared
/// frame, and the second may be a Stage Manager thumbnail.
pub fn diagnose_ambiguous_window(
    native: &NativeWindowInfo,
    candidates: &[CdpWindowCandidate],
    tolerance: f64,
) -> CorrelationLoss {
    let frame_matches = window_representatives(&native.title, native.title_shape, candidates)
        .iter()
        .filter(|candidate| {
            candidate
                .bounds
                .is_some_and(|bounds| bounds.approx_eq(&native.bounds, tolerance))
        })
        .count();
    if native.geometry_exact && frame_matches > 1 {
        return CorrelationLoss {
            cause: LOSS_FRAMES_SHARED,
            hint: "several browser windows share this window's frame and their titles do not \
                   single one out; move or resize one of them so each has its own frame, or \
                   close the extra windows, then bind again",
        };
    }
    diagnose_unbound_window(native, candidates, tolerance).unwrap_or(CorrelationLoss {
        cause: LOSS_TITLES_AMBIGUOUS,
        hint: "no browser window's frame matches this window and several windows hold a tab \
               with its title; give the window a distinct title or frame, or close the extra \
               windows, then bind again",
    })
}

/// A complete bipartite matching, optionally excluding one native/CDP edge.
/// Augmenting paths avoid enumerating the permutations of same-sized windows.
fn window_matching(edges: &[Vec<usize>], excluded: Option<(usize, usize)>) -> Option<Vec<usize>> {
    fn assign(
        left: usize,
        edges: &[Vec<usize>],
        excluded: Option<(usize, usize)>,
        seen: &mut [bool],
        owners: &mut [Option<usize>],
    ) -> bool {
        for &right in &edges[left] {
            if excluded == Some((left, right)) || seen[right] {
                continue;
            }
            seen[right] = true;
            if owners[right].is_none()
                || assign(owners[right].unwrap(), edges, excluded, seen, owners)
            {
                owners[right] = Some(left);
                return true;
            }
        }
        false
    }
    let mut owners = vec![None; edges.len()];
    for left in 0..edges.len() {
        if !assign(
            left,
            edges,
            excluded,
            &mut vec![false; edges.len()],
            &mut owners,
        ) {
            return None;
        }
    }
    let mut matching = vec![0; edges.len()];
    for (right, left) in owners.into_iter().enumerate() {
        matching[left?] = right;
    }
    Some(matching)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::types::{NativeOwnershipMethod, NativeOwnershipProof};

    fn native(title: &str, bounds: Rect) -> NativeWindowInfo {
        NativeWindowInfo {
            pid: 42,
            window_id: 7,
            title: title.into(),
            bounds,
            geometry_exact: true,
            ownership: NativeOwnershipProof {
                method: NativeOwnershipMethod::WindowServerOwner,
                owner_pid: 42,
                detail: None,
            },
            title_shape: NativeTitleShape::Full,
        }
    }

    fn cand(id: &str, title: &str, bounds: Rect) -> CdpWindowCandidate {
        CdpWindowCandidate {
            cdp_target_id: id.into(),
            cdp_window_id: Some(1),
            title: title.into(),
            url: format!("https://example.test/{id}"),
            bounds: Some(bounds),
        }
    }

    fn embedded_cand(id: &str, title: &str) -> CdpWindowCandidate {
        CdpWindowCandidate {
            cdp_target_id: id.into(),
            cdp_window_id: None,
            title: title.into(),
            url: format!("file:///fixture/{id}"),
            bounds: None,
        }
    }

    const B: Rect = Rect {
        x: 100.0,
        y: 50.0,
        width: 1200.0,
        height: 800.0,
    };
    const OTHER: Rect = Rect {
        x: 900.0,
        y: 400.0,
        width: 640.0,
        height: 480.0,
    };

    const LONG: &str =
        "Linux for M4 Macs with Vulkan 1.4; M5 Launch Imminent; Gravity Linux Release | Hacker News";
    const ELIDED: &str = "Linux for M4 Macs with Vulkan 1\u{2026}ty Linux Release | Hacker News";

    fn in_window(id: &str, title: &str, window: i64, bounds: Rect) -> CdpWindowCandidate {
        CdpWindowCandidate {
            cdp_window_id: Some(window),
            ..cand(id, title, bounds)
        }
    }

    #[test]
    fn elided_native_title_matches_its_long_tab_title() {
        assert!(title_matches(ELIDED, NativeTitleShape::Full, LONG));
        // The ellipsis stands for at least one character.
        assert!(!title_matches(
            ELIDED,
            NativeTitleShape::Full,
            "Linux for M4 Macs with Vulkan 1ty Linux Release | Hacker News"
        ));
        assert!(!title_matches(
            ELIDED,
            NativeTitleShape::Full,
            "Linux for M4 Macs with Vulkan 1.4 | Hacker News"
        ));
        // Part of the title still matches by containment, but does not account for all of it.
        assert!(title_matches(ELIDED, NativeTitleShape::Full, "Hacker News"));
        assert!(!elided_title_matches(ELIDED, "Hacker News"));
        assert!(elided_title_matches(ELIDED, LONG));
        // Without an ellipsis nothing is preferred: plain matching is unchanged.
        assert!(!elided_title_matches("Mail Inbox - Chrome", "Mail Inbox"));
        // Too little kept on one side is not evidence.
        assert!(!title_matches(
            "Linux\u{2026}ty Linux Release | Hacker News",
            NativeTitleShape::Full,
            LONG
        ));
        // Two ellipses: not one elision.
        assert!(!title_matches(
            "Linux for M4 Macs\u{2026}Vulkan\u{2026}ty Linux Release | Hacker News",
            NativeTitleShape::Full,
            LONG
        ));
        // Plain containment is unchanged.
        assert!(title_matches(
            "Docs - Chrome",
            NativeTitleShape::Full,
            "Docs"
        ));
    }

    #[test]
    fn elided_title_picks_between_maximized_windows() {
        let n = native(ELIDED, B);
        let cands = [
            in_window("a1", "Hacker News", 1, B),
            in_window("a2", LONG, 1, B),
            in_window("b1", "Fred again.. - YouTube", 2, B),
            in_window("b2", "Abacus - Wikipedia", 2, B),
        ];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, quality } => {
                assert_eq!(candidate.cdp_window_id, Some(1));
                assert_eq!(quality, BindingQuality::Exact);
            }
            other => panic!("expected the elided title to bind window 1, got {other:?}"),
        }
        assert_eq!(
            selected_tab_target_id(ELIDED, NativeTitleShape::Full, &cands, Some(1)),
            Some("a2")
        );
    }

    #[test]
    fn site_name_tab_in_the_other_window_does_not_block_the_full_title() {
        let n = native(ELIDED, B);
        let cands = [
            in_window("a", LONG, 1, B),
            in_window("b", "Hacker News", 2, B),
        ];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, .. } => assert_eq!(candidate.cdp_window_id, Some(1)),
            other => panic!("expected window 1, got {other:?}"),
        }
    }

    #[test]
    fn elided_title_shared_by_two_windows_stays_ambiguous() {
        let n = native(ELIDED, B);
        let cands = [in_window("a", LONG, 1, B), in_window("b", LONG, 2, B)];
        assert!(matches!(
            correlate(&n, &cands, 4.0),
            BindingOutcome::Ambiguous(2)
        ));
    }

    #[test]
    fn unique_bounds_match_is_exact() {
        let n = native("Docs - Chrome", B);
        let cands = [cand("t1", "Docs", B), cand("t2", "Mail", OTHER)];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, quality } => {
                assert_eq!(candidate.cdp_target_id, "t1");
                assert_eq!(quality, BindingQuality::Exact);
            }
            other => panic!("expected exact bound, got {other:?}"),
        }
    }

    #[test]
    fn bounds_within_tolerance_still_match() {
        let n = native("Docs - Chrome", B);
        let shifted = Rect {
            x: B.x + 3.0,
            y: B.y - 3.0,
            ..B
        };
        let cands = [cand("t1", "Docs", shifted)];
        assert!(matches!(
            correlate(&n, &cands, 4.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Exact,
                ..
            }
        ));
        // Same shift with a tighter tolerance → no geometric evidence,
        // and the title still rescues it as heuristic only.
        assert!(matches!(
            correlate(&n, &cands, 2.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Heuristic,
                ..
            }
        ));
    }

    #[test]
    fn outer_window_rect_restores_exact_match_when_visible_frame_is_inset() {
        let outer = B;
        let visible_frame = Rect {
            x: B.x + 8.0,
            y: B.y,
            width: B.width - 16.0,
            height: B.height - 8.0,
        };
        let candidate = cand("t1", "Docs", outer);

        assert!(matches!(
            correlate(
                &native("Docs - Chrome", visible_frame),
                std::slice::from_ref(&candidate),
                8.0
            ),
            BindingOutcome::Bound {
                quality: BindingQuality::Heuristic,
                ..
            }
        ));
        assert!(matches!(
            correlate(&native("Docs - Chrome", outer), &[candidate], 8.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Exact,
                ..
            }
        ));
    }

    #[test]
    fn multiple_tabs_in_one_window_are_one_exact_candidate() {
        // Multiple page targets are tabs, not competing native windows.
        let n = native("Checkout — Shop - Chrome", B);
        let cands = [cand("t1", "Checkout — Shop", B), cand("t2", "Cart", B)];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, quality } => {
                assert_eq!(candidate.cdp_target_id, "t1");
                assert_eq!(quality, BindingQuality::Exact);
            }
            other => panic!("expected tie-broken exact bound, got {other:?}"),
        }
    }

    #[test]
    fn same_title_tabs_in_one_window_are_still_one_exact_candidate() {
        let n = native("Checkout - Chrome", B);
        let cands = [cand("t1", "Checkout", B), cand("t2", "Checkout", B)];
        assert!(matches!(
            correlate(&n, &cands, 4.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Exact,
                ..
            }
        ));
    }

    #[test]
    fn selected_tab_requires_one_unique_native_title_match() {
        let tabs = [cand("first", "Checkout", B), cand("second", "Cart", B)];
        assert_eq!(
            selected_tab_target_id("Cart - Chrome", NativeTitleShape::Full, &tabs, Some(1)),
            Some("second")
        );

        let duplicate_titles = [cand("first", "Checkout", B), cand("second", "Checkout", B)];
        assert_eq!(
            selected_tab_target_id(
                "Checkout - Chrome",
                NativeTitleShape::Full,
                &duplicate_titles,
                Some(1)
            ),
            None
        );

        let substring_collision = [cand("first", "Mail", B), cand("second", "Mail Inbox", B)];
        assert_eq!(
            selected_tab_target_id(
                "Mail Inbox - Chrome",
                NativeTitleShape::Full,
                &substring_collision,
                Some(1)
            ),
            None
        );

        let empty_titles = [cand("first", "", B), cand("second", "", B)];
        assert_eq!(
            selected_tab_target_id("Chrome", NativeTitleShape::Full, &empty_titles, Some(1)),
            None
        );
    }

    #[test]
    fn embedded_single_page_is_selected_by_cardinality_only() {
        let one = [embedded_cand("only", "Fixture")];
        assert_eq!(
            selected_tab_target_id("Fixture", NativeTitleShape::Full, &one, None),
            Some("only")
        );

        let two = [
            embedded_cand("first", "Fixture"),
            embedded_cand("second", "Fixture"),
        ];
        assert_eq!(
            selected_tab_target_id("Fixture", NativeTitleShape::Full, &two, None),
            None
        );
    }

    #[test]
    fn unique_title_disambiguates_distinct_maximized_windows_with_shared_bounds() {
        let n = native("Docs - Chrome", B);
        let mut other_window = cand("t2", "Docs", B);
        other_window.cdp_window_id = Some(2);
        let cands = [cand("t1", "Mail", B), other_window];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, quality } => {
                assert_eq!(candidate.cdp_target_id, "t2");
                assert_eq!(quality, BindingQuality::Exact);
            }
            other => panic!("expected title-disambiguated exact bound, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_titles_keep_distinct_maximized_windows_ambiguous() {
        let n = native("Docs - Chrome", B);
        let mut other_window = cand("t2", "Docs", B);
        other_window.cdp_window_id = Some(2);
        assert_eq!(
            correlate(&n, &[cand("t1", "Docs", B), other_window], 4.0),
            BindingOutcome::Ambiguous(2)
        );
    }

    #[test]
    fn geometry_without_a_cdp_window_id_is_not_exact() {
        let n = native("Docs - Chrome", B);
        let mut candidate = cand("t1", "Docs", B);
        candidate.cdp_window_id = None;
        assert_eq!(correlate(&n, &[candidate], 4.0), BindingOutcome::None);
    }

    #[test]
    fn no_bounds_match_with_unique_title_is_heuristic() {
        let n = native("Docs - Chrome", B);
        let cands = [cand("t1", "Docs", OTHER), cand("t2", "Mail", OTHER)];
        assert!(matches!(
            correlate(&n, &cands, 4.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Heuristic,
                ..
            }
        ));
    }

    #[test]
    fn singleton_native_and_cdp_windows_are_exact_by_cardinality() {
        let candidates = [cand("t1", "Docs", B), cand("t2", "Mail", B)];
        let selected = cardinality_exact_candidate(
            "Docs - Chrome",
            NativeTitleShape::Full,
            &candidates,
            Some(true),
        )
        .expect("one native window and one CDP window must correlate");
        assert_eq!(selected.cdp_window_id, Some(1));
        assert_eq!(selected.cdp_target_id, "t1");
        assert!(cardinality_exact_candidate(
            "Docs - Chrome",
            NativeTitleShape::Full,
            &candidates,
            Some(false)
        )
        .is_none());
    }

    #[test]
    fn cardinality_never_picks_between_multiple_cdp_windows() {
        let mut second = cand("t2", "Docs", B);
        second.cdp_window_id = Some(2);
        assert!(cardinality_exact_candidate(
            "Docs - Chrome",
            NativeTitleShape::Full,
            &[cand("t1", "Docs", B), second],
            Some(true)
        )
        .is_none());
    }

    #[test]
    fn duplicate_title_only_matches_are_ambiguous() {
        let n = native("Docs - Chrome", B);
        let mut second = cand("t2", "Docs", OTHER);
        second.cdp_window_id = Some(2);
        assert_eq!(
            correlate(&n, &[cand("t1", "Docs", OTHER), second], 4.0),
            BindingOutcome::Ambiguous(2)
        );
    }

    #[test]
    fn unattested_geometry_never_mints_an_exact_binding() {
        let mut n = native("Docs - Chrome", B);
        n.geometry_exact = false;
        let cands = [cand("t1", "Docs", B)];
        assert!(matches!(
            correlate(&n, &cands, 4.0),
            BindingOutcome::Bound {
                quality: BindingQuality::Heuristic,
                ..
            }
        ));
    }

    #[test]
    fn embedded_fallback_requires_both_singleton_proofs() {
        let one = [embedded_cand("t1", "Fixture")];
        assert_eq!(
            embedded_single_page_candidate(&one, Some(true))
                .map(|candidate| candidate.cdp_target_id),
            Some("t1".to_owned())
        );
        assert!(embedded_single_page_candidate(&one, Some(false)).is_none());
        assert!(embedded_single_page_candidate(&one, None).is_none());
        let two = [embedded_cand("t1", "Fixture"), embedded_cand("t2", "Other")];
        assert!(embedded_single_page_candidate(&two, Some(true)).is_none());
        assert!(embedded_single_page_candidate(&[cand("t1", "Fixture", B)], Some(true)).is_none());
    }

    #[test]
    fn no_evidence_at_all_is_none() {
        let n = native("Spreadsheet - Chrome", B);
        let cands = [cand("t1", "Docs", OTHER), cand("t2", "Mail", OTHER)];
        assert_eq!(correlate(&n, &cands, 4.0), BindingOutcome::None);
        assert_eq!(correlate(&n, &[], 4.0), BindingOutcome::None);
    }

    #[test]
    fn empty_candidate_titles_never_title_match() {
        // An about:blank tab with an empty title must not win a
        // containment tie-break (every string contains "").
        let n = native("Docs - Chrome", B);
        let cands = [cand("t1", "", B), cand("t2", "Docs", B)];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, quality } => {
                assert_eq!(candidate.cdp_target_id, "t2");
                assert_eq!(quality, BindingQuality::Exact);
            }
            other => panic!("expected t2 exact, got {other:?}"),
        }
    }

    #[test]
    fn truncated_native_titles_match_the_tab_title_prefix() {
        const TRUNCATED: NativeTitleShape = NativeTitleShape::ProfilePrefixedTruncated;
        assert!(title_matches(
            "Work: (1) Example account (@…",
            TRUNCATED,
            "(1) Example account (@example) / X"
        ));
        assert!(title_matches(
            "Work: The Thursday Brief…",
            TRUNCATED,
            "The Thursday Brief - October 22"
        ));
        // Too little visible overlap, or no ellipsis, is not a match.
        assert!(!title_matches("Work: (1) U…", TRUNCATED, "(1) Unrelated"));
        assert!(!title_matches(
            "Work: The Thursday Brief",
            TRUNCATED,
            "The Thursday Brief - October 22"
        ));
        assert!(!title_matches(
            "Work: The Thursday Brief…",
            TRUNCATED,
            "Amazon.co.uk"
        ));
        // A short remainder like "Loading…" is too little to go on, and a tail
        // that starts mid-title is not the visible remainder.
        assert!(!title_matches(
            "Loading…",
            TRUNCATED,
            "Loading the dashboard"
        ));
        assert!(!title_matches(
            "Work: The Thursday Brief…",
            TRUNCATED,
            "Thursday Brief - October 22"
        ));

        // The profile name is not the tab title.
        assert!(!title_matches("Work: Invoic…", TRUNCATED, "Work"));
        assert!(!title_matches("Work: Inbox", TRUNCATED, "Work"));
        assert!(title_matches("Work: Inbox", TRUNCATED, "Inbox"));
        // A tab literally titled with an ellipsis matches; the whole native
        // title, profile prefix included, does not.
        assert!(title_matches("Work: Inbox…", TRUNCATED, "Inbox…"));
        assert!(!title_matches("Work: Inbox…", TRUNCATED, "Work: Inbox…"));
        // Part of the remainder is not the tab title.
        assert!(!title_matches("Work: (1) U…", TRUNCATED, "(1)"));
        assert!(!title_matches(
            "Work: The Thursday Brief…",
            TRUNCATED,
            "Brief"
        ));
        assert!(!title_matches("Work: Inbox", TRUNCATED, "In"));
        // Only a window that declares the truncated shape gets the prefix rule.
        assert!(!title_matches(
            "Incident: Quarterly forecast…",
            NativeTitleShape::Full,
            "Quarterly forecast - archive"
        ));

        let n = NativeWindowInfo {
            title_shape: TRUNCATED,
            ..native("Work: (1) Example account (@…", B)
        };
        let cands = [
            CdpWindowCandidate {
                cdp_window_id: Some(1),
                ..cand("t1", "(1) Example account (@example) / X", B)
            },
            CdpWindowCandidate {
                cdp_window_id: Some(2),
                ..cand("t2", "Amazon.co.uk: Low Prices", B)
            },
        ];
        match correlate(&n, &cands, 4.0) {
            BindingOutcome::Bound { candidate, .. } => assert_eq!(candidate.cdp_target_id, "t1"),
            other => panic!("expected t1, got {other:?}"),
        }
    }
    fn shared_bounds_fixture() -> (
        NativeWindowInfo,
        Vec<NativeWindowInfo>,
        Vec<CdpWindowCandidate>,
    ) {
        let a = native("Page X - Chrome", B);
        let mut b = native("Other page - Chrome", B);
        b.window_id = 8;
        let mut b_selected = cand("b-selected", "Other page", B);
        b_selected.cdp_window_id = Some(2);
        let mut b_background = cand("b-background", "Page X", B);
        b_background.cdp_window_id = Some(2);
        (
            a.clone(),
            vec![a, b],
            vec![cand("a-selected", "Page X", B), b_selected, b_background],
        )
    }

    #[test]
    fn peer_native_titles_disambiguate_a_duplicate_background_tab() {
        let (a, windows, candidates) = shared_bounds_fixture();
        assert_eq!(
            correlate(&a, &candidates, 4.0),
            BindingOutcome::Ambiguous(2)
        );
        for candidates in [candidates.clone(), candidates.into_iter().rev().collect()] {
            let result = correlate_with_native_windows(&a, &candidates, &windows, 4.0);
            assert!(
                matches!(result, BindingOutcome::Bound { candidate, quality: BindingQuality::Exact }
                if candidate.cdp_window_id == Some(1) && candidate.cdp_target_id == "a-selected")
            );
        }
    }

    #[test]
    fn peer_proof_requires_complete_current_owned_geometry() {
        let (a, windows, candidates) = shared_bounds_fixture();
        let assert_ambiguous = |windows: &[NativeWindowInfo]| {
            assert_eq!(
                correlate_with_native_windows(&a, &candidates, windows, 4.0),
                BindingOutcome::Ambiguous(2)
            );
        };
        assert_ambiguous(&windows[..1]);
        for mutate in [0, 1, 2, 3, 4, 5] {
            let mut invalid = windows.clone();
            match mutate {
                0 => invalid[1].ownership.owner_pid = 99,
                1 => invalid[1].pid = 99,
                2 => invalid[1].geometry_exact = false,
                3 => invalid[0].title = "changed while enumerating".into(),
                4 => invalid[1].window_id = a.window_id,
                _ => invalid[1].bounds = OTHER,
            }
            assert_ambiguous(&invalid);
        }
    }

    #[test]
    fn peer_proof_does_not_change_an_existing_exact_binding() {
        let a = native("Page X - Chrome", B);
        let candidates = vec![cand("a-selected", "Page X", B)];
        assert_eq!(
            correlate_with_native_windows(&a, &candidates, &[], 4.0),
            correlate(&a, &candidates, 4.0)
        );
    }

    #[test]
    fn requested_window_can_be_forced_while_peers_remain_ambiguous() {
        let (a, mut windows, mut candidates) = shared_bounds_fixture();
        let mut third = windows[1].clone();
        third.window_id = 9;
        windows.push(third);
        let mut third_tab = cand("third", "Other page", B);
        third_tab.cdp_window_id = Some(3);
        candidates.push(third_tab);
        assert!(
            matches!(correlate_with_native_windows(&a, &candidates, &windows, 4.0),
            BindingOutcome::Bound { candidate, quality: BindingQuality::Exact } if candidate.cdp_window_id == Some(1))
        );
    }

    #[test]
    fn matching_agrees_with_every_three_by_three_assignment() {
        let permutations = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for bits in 0..512 {
            let edges = (0..3)
                .map(|left| {
                    (0..3)
                        .filter(|right| bits & (1 << (left * 3 + right)) != 0)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            for excluded in [None, Some((0, 0)), Some((0, 1)), Some((0, 2))] {
                let expected = permutations.iter().any(|assignment| {
                    (0..3).all(|left| {
                        edges[left].contains(&assignment[left])
                            && excluded != Some((left, assignment[left]))
                    })
                });
                assert_eq!(
                    window_matching(&edges, excluded).is_some(),
                    expected,
                    "bits={bits}, excluded={excluded:?}"
                );
            }
        }
    }

    #[test]
    fn peer_proof_refuses_missing_or_inconsistent_cdp_geometry() {
        let (a, windows, candidates) = shared_bounds_fixture();
        for bounds in [None, Some(OTHER)] {
            let mut inconsistent = candidates.clone();
            inconsistent[2].bounds = bounds;
            assert_eq!(
                correlate_with_native_windows(&a, &inconsistent, &windows, 4.0),
                correlate(&a, &inconsistent, 4.0)
            );
        }
    }

    #[test]
    fn correlation_loss_names_a_stage_manager_thumbnail() {
        // Stage Manager shrinks the native window into its strip while the
        // browser keeps reporting its full frame (trycua/cua#8714).
        let thumb = native("Docs - Chrome", Rect::new(-262.0, 300.0, 190.0, 157.0));
        let full = Rect::new(0.0, 25.0, 1200.0, 800.0);
        let candidates = [cand("A", "Docs", full)];
        let loss = diagnose_correlation_loss(&thumb, Some(1), Some(full), &candidates, 4.0);
        assert_eq!(loss.cause, LOSS_NATIVE_WINDOW_THUMBNAIL);
        assert!(loss.hint.contains("Stage Manager"), "{}", loss.hint);
        assert_eq!(
            diagnose_unbound_window(&thumb, &candidates, 4.0).map(|loss| loss.cause),
            Some(LOSS_NATIVE_WINDOW_THUMBNAIL)
        );
    }

    #[test]
    fn correlation_loss_names_a_frame_shared_with_another_window() {
        let frame = Rect::new(0.0, 25.0, 1200.0, 800.0);
        let window = native("Docs - Chrome", frame);
        let mut other = cand("B", "Mail", frame);
        other.cdp_window_id = Some(2);
        let candidates = [
            cand("A", "Docs", Rect::new(40.0, 65.0, 1200.0, 800.0)),
            other,
        ];
        let loss = diagnose_correlation_loss(
            &window,
            Some(1),
            Some(Rect::new(40.0, 65.0, 1200.0, 800.0)),
            &candidates,
            4.0,
        );
        assert_eq!(loss.cause, LOSS_FRAME_SHARED);
    }

    #[test]
    fn correlation_loss_separates_a_moved_window_and_missing_evidence() {
        let window = native("Docs - Chrome", Rect::new(100.0, 100.0, 1200.0, 800.0));
        let bound = Rect::new(0.0, 25.0, 1200.0, 800.0);
        let candidates = [cand("A", "Docs", bound)];
        assert_eq!(
            diagnose_correlation_loss(&window, Some(1), Some(bound), &candidates, 4.0).cause,
            LOSS_FRAME_MOVED
        );
        // A moved full-size window is not a thumbnail.
        assert_eq!(diagnose_unbound_window(&window, &candidates, 4.0), None);
        assert_eq!(
            diagnose_correlation_loss(&window, Some(1), None, &candidates, 4.0).cause,
            LOSS_CDP_BOUNDS_UNAVAILABLE
        );
        let mut inexact = window.clone();
        inexact.geometry_exact = false;
        assert_eq!(
            diagnose_correlation_loss(&inexact, Some(1), Some(bound), &candidates, 4.0).cause,
            LOSS_NATIVE_GEOMETRY_INEXACT
        );
        assert_eq!(diagnose_unbound_window(&inexact, &candidates, 4.0), None);
    }

    #[test]
    fn ambiguous_bind_names_a_shared_frame_only_when_frames_match() {
        let frame = Rect::new(0.0, 25.0, 1200.0, 800.0);
        let mut second = cand("B", "Docs", frame);
        second.cdp_window_id = Some(2);
        let shared = [cand("A", "Docs", frame), second.clone()];
        let window = native("Docs - Chrome", frame);
        assert_eq!(
            diagnose_ambiguous_window(&window, &shared, 4.0).cause,
            LOSS_FRAMES_SHARED
        );
        // A thumbnail whose title two windows hold is title-only ambiguity,
        // not a shared frame (trycua/cua#8714).
        let thumb = native("Docs - Chrome", Rect::new(-262.0, 300.0, 190.0, 157.0));
        assert!(matches!(
            correlate(&thumb, &shared, 4.0),
            BindingOutcome::Ambiguous(2)
        ));
        assert_eq!(
            diagnose_ambiguous_window(&thumb, &shared, 4.0).cause,
            LOSS_NATIVE_WINDOW_THUMBNAIL
        );
        let mut moved = second;
        moved.bounds = Some(Rect::new(300.0, 300.0, 900.0, 700.0));
        let apart = [
            cand("A", "Docs", Rect::new(500.0, 25.0, 1000.0, 800.0)),
            moved,
        ];
        assert_eq!(
            diagnose_ambiguous_window(&window, &apart, 4.0).cause,
            LOSS_TITLES_AMBIGUOUS
        );
    }
}
