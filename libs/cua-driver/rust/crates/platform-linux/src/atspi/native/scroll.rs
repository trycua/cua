// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Scrolling through element actions, proven by the content moving.

use super::*;

/// A mutation was attempted; callers must not replay through another route.
#[derive(Debug)]
pub(crate) struct ScrollProgress {
    pub acknowledged: u32,
    pub complete: bool,
    pub detail: Option<String>,
}

pub(super) fn finish_scroll(
    result: Result<()>,
    attempted: bool,
    acknowledged: u32,
) -> Result<ScrollProgress> {
    match result {
        Ok(()) => Ok(ScrollProgress {
            acknowledged,
            complete: true,
            detail: None,
        }),
        Err(error) if attempted => Ok(ScrollProgress {
            acknowledged,
            complete: false,
            detail: Some(error.to_string()),
        }),
        Err(error) => Err(error),
    }
}

pub(super) async fn scroll_sequence<D, DF, S, SF>(
    amount: usize,
    mut baseline: Option<Vec<(i64, i64)>>,
    attempted: &std::cell::Cell<bool>,
    acknowledged: &std::cell::Cell<u32>,
    mut dispatch: D,
    mut settle: S,
) -> Result<()>
where
    D: FnMut() -> DF,
    DF: Future<Output = Result<bool>>,
    S: FnMut(Vec<(i64, i64)>) -> SF,
    SF: Future<Output = Result<Vec<(i64, i64)>>>,
{
    for step in 0..amount.max(1) {
        tracing::debug!(
            "scroll sequence dispatch step={} baseline={baseline:?}",
            step + 1
        );
        let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
        attempted.set(true);
        if !tokio::time::timeout_at(deadline, dispatch())
            .await
            .map_err(|_| anyhow!("scroll action timed out"))??
        {
            return Err(anyhow!("scroll action returned false"));
        }
        acknowledged.set(acknowledged.get() + 1);
        tracing::debug!("scroll sequence acknowledged step={}", step + 1);
        if step + 1 < amount {
            if let Some(previous) = baseline.take() {
                baseline = Some(
                    tokio::time::timeout_at(deadline, settle(previous))
                        .await
                        .map_err(|_| anyhow!("scroll movement did not settle before deadline"))??,
                );
            }
        }
    }
    Ok(())
}

/// The `ActionProxy` and index of the action that scrolls `proxies`' element
/// in `direction`, if it has one.
pub(super) async fn directional_scroll_action<'a>(
    proxies: &atspi::proxy::proxy_ext::Proxies<'a>,
    direction: &str,
) -> Option<(atspi::proxy::action::ActionProxy<'a>, i32)> {
    let wanted = match direction {
        "up" => ["scrollup", "scrollbackward"],
        "left" => ["scrollleft", "scrollbackward"],
        "right" => ["scrollright", "scrollforward"],
        _ => ["scrolldown", "scrollforward"],
    };
    let action = proxies.action().await.ok()?;
    let count = call(action.n_actions())
        .await
        .and_then(|result| result.ok())
        .unwrap_or(0);
    for action_index in 0..count {
        if let Some(Ok(name)) = call(action.get_name(action_index)).await {
            let normalized: String = name
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .flat_map(|ch| ch.to_lowercase())
                .collect();
            if wanted.iter().any(|candidate| *candidate == normalized) {
                return Some((action, action_index));
            }
        }
    }
    None
}

/// `target`'s ancestors, nearest first, from the walk's [`true_parents`]:
/// the chain stops at its top-level, never crossing into another frame.
pub(super) fn ancestor_chain(parents: &[Option<usize>], target: usize) -> Vec<usize> {
    let mut ancestors = Vec::new();
    let mut next = parents.get(target).copied().flatten();
    while let Some(index) = next {
        ancestors.push(index);
        next = parents.get(index).copied().flatten();
    }
    ancestors
}

pub(super) fn descendant_indices(depths: impl Iterator<Item = usize>, target: usize) -> Vec<usize> {
    let depths: Vec<_> = depths.collect();
    ((target + 1)..depths.len())
        .take_while(|&index| depths[index] > depths[target])
        .take(64)
        .collect()
}

pub(super) fn relative_position(
    target: (i32, i32, i32, i32),
    probe: (i32, i32, i32, i32),
) -> Option<(i64, i64)> {
    let valid =
        |(x, y, w, h): (i32, i32, i32, i32)| x != i32::MIN && y != i32::MIN && w > 0 && h > 0;
    (valid(target) && valid(probe)).then(|| {
        (
            i64::from(probe.0) - i64::from(target.0),
            i64::from(probe.1) - i64::from(target.1),
        )
    })
}

pub(super) struct PageMotion {
    pub(super) baseline: Vec<(i64, i64)>,
    pub(super) previous: Vec<(i64, i64)>,
    pub(super) stable: usize,
}

impl PageMotion {
    pub(super) fn new(baseline: Vec<(i64, i64)>) -> Self {
        Self {
            previous: baseline.clone(),
            baseline,
            stable: 0,
        }
    }

    pub(super) fn observe(&mut self, sample: &[(i64, i64)], direction: &str) -> bool {
        if sample.len() != self.baseline.len() || sample.is_empty() {
            return false;
        }
        let axis = |point: (i64, i64)| {
            if matches!(direction, "left" | "right") {
                point.0
            } else {
                point.1
            }
        };
        let moved = sample.iter().zip(&self.baseline).any(|(&now, &before)| {
            if matches!(direction, "up" | "left") {
                axis(now) > axis(before)
            } else {
                axis(now) < axis(before)
            }
        });
        self.stable = if moved && sample == self.previous {
            self.stable + 1
        } else {
            0
        };
        self.previous = sample.to_vec();
        self.stable >= 2
    }
}

pub(super) async fn sample_page_probes(
    target: &atspi::proxy::component::ComponentProxy<'_>,
    probes: &[atspi::proxy::component::ComponentProxy<'_>],
    coord: CoordType,
) -> Result<Vec<(i64, i64)>> {
    let before = call(target.get_extents(coord))
        .await
        .and_then(|r| r.ok())
        .ok_or_else(|| anyhow!("scroll target geometry unavailable"))?;
    let mut sample = Vec::new();
    for probe in probes {
        let bounds = call(probe.get_extents(coord))
            .await
            .and_then(|r| r.ok())
            .ok_or_else(|| anyhow!("scroll probe disappeared"))?;
        sample.push(
            relative_position(before, bounds)
                .ok_or_else(|| anyhow!("scroll probe geometry invalid"))?,
        );
    }
    let after = call(target.get_extents(coord)).await.and_then(|r| r.ok());
    if after != Some(before) {
        return Err(anyhow!("scroll target geometry changed during observation"));
    }
    Ok(sample)
}

/// Invoke the original target's semantic scroll action, its Value, or else
/// the nearest ancestor's scroll action, pacing multi-page requests with the
/// scrolled node's descendant motion. `Err` means no mutation was attempted;
/// an incomplete `ScrollProgress` preserves uncertainty after an attempted
/// mutation. An identity the fresh walk no longer has is
/// [`CachedElementGone`].
pub(crate) fn scroll_element(
    pid: u32,
    element: &WindowElement,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    let attempted = std::cell::Cell::new(false);
    let acknowledged = std::cell::Cell::new(0);
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = element.find(&visited).ok_or_else(|| match element {
                WindowElement::Index(idx) => {
                    anyhow!("element {idx} not found (total: {})", visited.len())
                }
                WindowElement::Identity(_) => CachedElementGone(
                    "the observed element is no longer in the application's accessibility tree"
                        .into(),
                )
                .into(),
            })?;
            let target_proxies = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let target_index = visited
                .iter()
                .position(|node| std::ptr::eq(node, target))
                .expect("target found in this walk");
            // The element's own directional scroll action, else its Value
            // (a scroll bar or slider), else the nearest ancestor that scrolls
            // in that direction: what a wheel turned over the element moves.
            // Chromium gives a page's controls no scroll actions of their own;
            // only the document and scrollable regions carry them.
            let mut host = None;
            if let Some(found) = directional_scroll_action(&target_proxies, direction).await {
                host = Some((target_index, target_proxies.clone(), found));
            } else if !target.has_value {
                for index in ancestor_chain(&true_parents(&visited), target_index) {
                    let Some(Ok(proxies)) = call(visited[index].acc.proxies()).await else {
                        continue;
                    };
                    if let Some(found) = directional_scroll_action(&proxies, direction).await {
                        tracing::debug!(
                            "scroll_element: element has no scroll route; scrolling ancestor {index}"
                        );
                        host = Some((index, proxies, found));
                        break;
                    }
                }
            }

            if let Some((host_index, proxies, (action, action_index))) = host {
                let mut observation = None;
                if by == cua_driver_contract::ScrollBy::Page && amount > 1 {
                    // Probe the node that actually scrolls: its descendants
                    // move relative to its own extents.
                    let component = proxies.component().await?;
                    let mut probes = Vec::new();
                    // Fix probe identities before dispatch; never replace vanished descendants.
                    for index in
                        descendant_indices(visited.iter().map(|node| node.depth), host_index)
                    {
                        if !visited[index].has_component {
                            continue;
                        }
                        if let Some(Ok(proxies)) = call(visited[index].acc.proxies()).await {
                            if let Some(Ok(probe)) = call(proxies.component()).await {
                                probes.push(probe);
                            }
                        }
                    }
                    for coord in [CoordType::Window, CoordType::Screen] {
                        let mut usable = Vec::new();
                        for probe in &probes {
                            if sample_page_probes(&component, std::slice::from_ref(probe), coord)
                                .await
                                .is_ok()
                            {
                                usable.push(probe.clone());
                                if usable.len() == 8 {
                                    break;
                                }
                            }
                        }
                        if !usable.is_empty() {
                            let baseline = sample_page_probes(&component, &usable, coord).await?;
                            observation = Some((component.clone(), usable, coord, baseline));
                            break;
                        }
                    }
                    if observation.is_none() {
                        return Err(anyhow!("no usable descendant scroll probes"));
                    }
                }
                scroll_sequence(
                    amount,
                    observation.as_ref().map(|o| o.3.clone()),
                    &attempted,
                    &acknowledged,
                    || async { action.do_action(action_index).await.map_err(Into::into) },
                    |baseline| async {
                        let (component, probes, coord, _) = observation
                            .as_ref()
                            .expect("page probes selected before dispatch");
                        let mut motion = PageMotion::new(baseline);
                        let started = tokio::time::Instant::now();
                        loop {
                            let sample = sample_page_probes(component, probes, *coord).await?;
                            let settled = motion.observe(&sample, direction);
                            tracing::debug!(
                                "scroll sequence sample elapsed_ms={} positions={sample:?} settled={settled}",
                                started.elapsed().as_millis()
                            );
                            if settled {
                                return Ok(sample);
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    },
                )
                .await?;
                return Ok(());
            }

            if target.has_value {
                let value = target_proxies
                    .value()
                    .await
                    .map_err(|e| anyhow!("Value interface unavailable: {e}"))?;
                let current = call(value.current_value())
                    .await
                    .and_then(|result| result.ok())
                    .ok_or_else(|| anyhow!("scroll value lookup timed out"))?;
                let minimum = call(value.minimum_value())
                    .await
                    .and_then(|result| result.ok())
                    .unwrap_or(current);
                let maximum = call(value.maximum_value())
                    .await
                    .and_then(|result| result.ok())
                    .unwrap_or(current);
                let increment = call(value.minimum_increment())
                    .await
                    .and_then(|result| result.ok())
                    .filter(|increment| *increment > 0.0)
                    .unwrap_or(1.0);
                let sign = if matches!(direction, "up" | "left") {
                    -1.0
                } else {
                    1.0
                };
                let next =
                    (current + sign * increment * amount.max(1) as f64).clamp(minimum, maximum);
                attempted.set(true);
                call(value.set_current_value(next))
                    .await
                    .and_then(|result| result.ok())
                    .ok_or_else(|| anyhow!("scroll value update timed out"))?;
                acknowledged.set(1);
                return Ok(());
            }

            Err(anyhow!(
                "neither the element nor any ancestor exposes a directional scroll action, \
                 and the element has no Value"
            ))
        },
        || Err(anyhow!("scroll_element timed out for pid {pid}")),
    );
    finish_scroll(result, attempted.get(), acknowledged.get())
}

#[cfg(test)]
mod page_scroll_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn ancestors_are_the_true_parent_chain_nearest_first() {
        let parents = |nodes: &[(usize, usize)]| {
            let mut chain = ParentChain::default();
            nodes
                .iter()
                .enumerate()
                .map(|(pos, (depth, frame))| chain.next(pos, *depth, *frame))
                .collect::<Vec<_>>()
        };
        // 0 frame, 1 document, 2 section, 3 sibling button, 4 target button.
        let page = parents(&[(0, 0), (1, 0), (2, 0), (3, 0), (3, 0)]);
        assert_eq!(ancestor_chain(&page, 4), vec![2, 1, 0]);
        // A sibling subtree before the target is not an ancestor.
        let sibling = parents(&[(0, 0), (1, 0), (2, 0), (3, 0), (1, 0), (2, 0)]);
        assert_eq!(ancestor_chain(&sibling, 5), vec![4, 0]);
        // Ancestry never crosses into an earlier top-level frame.
        let frames = parents(&[(0, 0), (1, 0), (2, 0), (1, 1), (2, 1)]);
        assert_eq!(ancestor_chain(&frames, 4), vec![3]);
        assert!(ancestor_chain(&page, 0).is_empty());
        assert!(ancestor_chain(&page, 9).is_empty());
    }

    #[test]
    fn probes_are_bounded_descendants_in_preorder() {
        assert_eq!(
            descendant_indices([0, 1, 2, 3, 2, 1, 2].into_iter(), 1),
            vec![2, 3, 4]
        );
        assert!(descendant_indices([0, 1, 1].into_iter(), 1).is_empty());
        assert_eq!(
            descendant_indices(std::iter::once(0).chain(std::iter::repeat_n(1, 100)), 0).len(),
            64
        );
    }

    #[test]
    fn relative_geometry_rejects_unrealized_and_window_motion() {
        assert_eq!(
            relative_position((10, 20, 200, 100), (30, 60, 10, 10)),
            Some((20, 40))
        );
        assert_eq!(
            relative_position((110, 220, 200, 100), (130, 260, 10, 10)),
            Some((20, 40))
        );
        assert!(relative_position((0, 0, 200, 100), (i32::MIN, 0, 10, 10)).is_none());
        assert!(relative_position((0, 0, 0, 100), (0, 0, 10, 10)).is_none());
        let mut motion = PageMotion::new(vec![(20, 40)]);
        for _ in 0..10 {
            assert!(!motion.observe(&[(20, 40)], "down"));
        }
    }

    #[test]
    fn directional_motion_requires_consecutive_stable_samples() {
        for (direction, moved) in [
            ("down", (20, 10)),
            ("up", (20, 70)),
            ("left", (50, 40)),
            ("right", (-10, 40)),
        ] {
            let mut motion = PageMotion::new(vec![(20, 40)]);
            assert!(!motion.observe(&[moved], direction));
            assert!(!motion.observe(&[moved], direction));
            assert!(motion.observe(&[moved], direction));
        }
        let mut motion = PageMotion::new(vec![(20, 40)]);
        for _ in 0..4 {
            assert!(!motion.observe(&[(20, 70)], "down"));
        }
        assert!(!motion.observe(&[], "down"));
    }

    #[tokio::test(start_paused = true)]
    async fn asynchronous_page_ack_waits_for_movement_and_stability() {
        let events = RefCell::new(Vec::new());
        let attempted = Cell::new(false);
        let acknowledged = Cell::new(0);
        scroll_sequence(
            2,
            Some(vec![(0, 100)]),
            &attempted,
            &acknowledged,
            || async {
                events.borrow_mut().push("ack");
                Ok(true)
            },
            |baseline| async {
                let mut motion = PageMotion::new(baseline);
                for (event, y) in [
                    ("unchanged", 100),
                    ("move", 0),
                    ("stable", 0),
                    ("stable", 0),
                ] {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    events.borrow_mut().push(event);
                    if motion.observe(&[(0, y)], "down") {
                        return Ok(vec![(0, y)]);
                    }
                }
                unreachable!()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec!["ack", "unchanged", "move", "stable", "stable", "ack"]
        );
        assert_eq!(acknowledged.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_or_timed_out_attempts_never_become_fallback() {
        for successful_before in [0, 1] {
            for timeout in [false, true] {
                let attempted = Cell::new(false);
                let acknowledged = Cell::new(0);
                let result = scroll_sequence(
                    2,
                    None,
                    &attempted,
                    &acknowledged,
                    || async {
                        if acknowledged.get() < successful_before {
                            return Ok(true);
                        }
                        if timeout {
                            std::future::pending::<()>().await;
                        }
                        Ok(false)
                    },
                    |baseline| async { Ok(baseline) },
                )
                .await;
                let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
                assert!(!outcome.complete);
                assert_eq!(outcome.acknowledged, successful_before);
            }
        }
        assert!(finish_scroll(Err(anyhow!("unsupported before dispatch")), false, 0).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn missing_or_stalled_probe_stops_after_first_ack() {
        for timeout in [false, true] {
            let attempted = Cell::new(false);
            let acknowledged = Cell::new(0);
            let result = scroll_sequence(
                2,
                Some(vec![(0, 100)]),
                &attempted,
                &acknowledged,
                || async { Ok(true) },
                |_| async {
                    if timeout {
                        std::future::pending::<()>().await;
                    }
                    Err(anyhow!("probe disappeared"))
                },
            )
            .await;
            let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
            assert!(!outcome.complete);
            assert_eq!(outcome.acknowledged, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn overall_timeout_retains_progress() {
        let attempted = Cell::new(false);
        let acknowledged = Cell::new(0);
        let result = tokio::time::timeout(
            Duration::from_millis(1),
            scroll_sequence(
                2,
                Some(vec![(0, 100)]),
                &attempted,
                &acknowledged,
                || async { Ok(true) },
                |_| std::future::pending::<Result<Vec<(i64, i64)>>>(),
            ),
        )
        .await
        .map_err(|_| anyhow!("overall timeout"))
        .and_then(|r| r);
        let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
        assert_eq!(outcome.acknowledged, 1);
        assert!(!outcome.complete);
    }
}
