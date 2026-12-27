// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Waking accessibility trees that are off, and apps that do not answer.

use super::*;

/// How long a woken Chromium tree gets to publish its page, counted from the
/// first walk that waited for it. A tab without content (about:blank) never
/// does, and costs this once per window.
pub(super) const CHROMIUM_TREE_SETTLE: Duration = Duration::from_millis(500);

pub(super) const CHROMIUM_TREE_POLL: Duration = Duration::from_millis(25);

/// Why a Chromium settle attempt did not finish and should be retried on the
/// next walk.
pub(super) enum SettlePending {
    /// Confirmed `chromium` toolkit whose web document had no children before
    /// the bounded wait ran out or a probe failed.
    Chromium,
    /// `toolkit_name` did not answer in time.
    ToolkitUnknown,
}

/// Wait, bounded, for a Chromium tree that this walk just turned on to
/// publish the page under `root` (the caller's window, else the application).
///
/// Chromium, and so every Chromium browser and Electron app, keeps its tree
/// off on Linux until a client reads an object's attributes or relations, as
/// Orca does, so no `--force-renderer-accessibility` flag is needed. It then
/// builds the tree asynchronously: for a few tens of milliseconds the web
/// document exists with no children, and a walk started then returns only
/// the window chrome. Every probe shares the settle deadline, so a slow
/// accessibility service costs at most that, never the walk's budget.
///
/// `Err` when the page has had less than [`CHROMIUM_TREE_SETTLE`] since
/// `started` or gave no answer; the caller retries it on its next walk. A page
/// still empty after that (about:blank) is final.
pub(super) async fn settle_woken_chromium_tree(
    conn: &AccessibilityConnection,
    app: &AccessibleProxy<'_>,
    root: &RawObjectRef,
    started: tokio::time::Instant,
) -> std::result::Result<(), SettlePending> {
    let window = CHROMIUM_TREE_SETTLE.min(remaining_budget() / 2);
    let until = tokio::time::Instant::now() + window;
    OP_DEADLINE
        .scope(until, async {
            match toolkit_of(app).await {
                Some(toolkit) if crate::chromium::is_chromium_toolkit(&toolkit) => {}
                Some(_) => return Ok(()),
                None => return Err(SettlePending::ToolkitUnknown),
            }
            poll_web_document(started, until, || web_document_populated(conn, root)).await
        })
        .await
}

/// Poll `populated` until it holds, `until` passes, or the page has had
/// [`CHROMIUM_TREE_SETTLE`] since `started`. A default 1 s walk cannot wait
/// that long itself, so its next walk ends the settle with one probe.
pub(super) async fn poll_web_document<F>(
    started: tokio::time::Instant,
    until: tokio::time::Instant,
    mut populated: impl FnMut() -> F,
) -> std::result::Result<(), SettlePending>
where
    F: Future<Output = Option<bool>>,
{
    let settled_at = started + CHROMIUM_TREE_SETTLE;
    loop {
        match populated().await {
            Some(true) => return Ok(()),
            Some(false) => {}
            None => return Err(SettlePending::Chromium),
        }
        if tokio::time::Instant::now() + CHROMIUM_TREE_POLL >= settled_at.min(until) {
            tracing::debug!(
                "woken Chromium tree published no web content in time; walking it as is"
            );
            return if until < settled_at {
                Err(SettlePending::Chromium)
            } else {
                Ok(())
            };
        }
        tokio::time::sleep(CHROMIUM_TREE_POLL).await;
    }
}

/// Whether any web document under `root` has children, found with one
/// `Collection.GetMatches` instead of a walk. `None` when `root` cannot
/// answer in time.
pub(super) async fn web_document_populated(
    conn: &AccessibilityConnection,
    root: &RawObjectRef,
) -> Option<bool> {
    let collection = atspi::proxy::collection::CollectionProxy::builder(conn.connection())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination(root.name.clone())
        .ok()?
        .path(root.path.clone())
        .ok()?
        .build()
        .await
        .ok()?;
    let rule = atspi::ObjectMatchRule::builder()
        .roles(&[atspi::Role::DocumentWeb], atspi::MatchType::Any)
        .build();
    let documents = call(collection.get_matches(rule, atspi::SortOrder::Canonical, 0, true))
        .await?
        .ok()?;
    for document in documents.iter().filter_map(RawObjectRef::from_atspi) {
        if call(raw_child_count(conn.connection(), &document))
            .await?
            .ok()?
            > 0
        {
            return Some(true);
        }
    }
    Some(false)
}

pub(super) fn unresponsive_pids() -> &'static Mutex<HashSet<u32>> {
    static PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) fn unresponsive_collected<'a>() -> Collected<'a> {
    Collected {
        visited: Vec::new(),
        scoped_frame: None,
        truncation: Some(Truncation {
            reason: "app_unresponsive",
            visited: 0,
            pending: 0,
        }),
        web_content_pending: false,
    }
}

/// Mark `pid` unresponsive until `probe` ends. A probe that ends without a
/// reply also clears the mark, so a walk after an app resumes reads it again
/// instead of reporting a stale `app_unresponsive`.
pub(super) fn mark_unresponsive_until(pid: u32, probe: impl Future<Output = ()> + Send + 'static) {
    if !unresponsive_pids().lock().unwrap().insert(pid) {
        return;
    }
    runtime().spawn(async move {
        probe.await;
        unresponsive_pids().lock().unwrap().remove(&pid);
    });
}

pub(super) fn still_unresponsive(pid: u32) -> bool {
    unresponsive_pids().lock().unwrap().contains(&pid)
}

/// Send `pid`'s accessibility wake once per process, on its own task, and
/// return a flag that turns true once it is answered or timed out. A walk
/// whose budget runs out first leaves the wake in flight for the next walk
/// instead of sending it again.
pub(super) fn wake_once<F>(
    pid: u32,
    bus: &str,
    wake: impl FnOnce() -> F,
) -> tokio::sync::watch::Receiver<bool>
where
    F: Future<Output = ()> + Send + 'static,
{
    type Wakes = HashMap<(u32, String), tokio::sync::watch::Receiver<bool>>;
    static WAKES: OnceLock<Mutex<Wakes>> = OnceLock::new();
    WAKES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry((pid, bus.to_owned()))
        .or_insert_with(|| {
            let (done, woken) = tokio::sync::watch::channel(false);
            let wake = wake();
            tokio::spawn(async move {
                wake.await;
                let _ = done.send(true);
            });
            woken
        })
        .clone()
}

/// The settle of one window or application root of a process, run once.
pub(super) type OnceKey = (u32, String, String);

#[derive(Default)]
pub(super) struct Settle {
    /// When a walk first waited for the page.
    pub(super) started: OnceLock<tokio::time::Instant>,
    pub(super) done: tokio::sync::OnceCell<()>,
}

pub(super) fn once_per(pid: u32, root: &RawObjectRef) -> std::sync::Arc<Settle> {
    static ONCE: OnceLock<Mutex<HashMap<OnceKey, std::sync::Arc<Settle>>>> = OnceLock::new();
    let key = (pid, root.name.clone(), root.path.clone());
    ONCE.get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .clone()
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_walk_that_gives_up_on_the_wake_leaves_it_in_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENT: AtomicUsize = AtomicUsize::new(0);
        let slow_wake = || async {
            SENT.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let walk = move |budget: Duration| {
            OP_DEADLINE.scope(tokio::time::Instant::now() + budget, async move {
                let mut woken = wake_once(u32::MAX, ":1.1", slow_wake);
                let in_time = within_half_budget(woken.wait_for(|done| *done))
                    .await
                    .is_some();
                in_time
            })
        };
        assert!(
            !walk(Duration::from_millis(200)).await,
            "the first walk outlasted its half budget"
        );
        assert!(
            walk(Duration::from_secs(2)).await,
            "the next walk did not see the in-flight wake finish"
        );
        assert_eq!(SENT.load(Ordering::SeqCst), 1, "the wake was sent again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_walk_waiting_on_another_walks_settle_keeps_half_its_budget() {
        let root = RawObjectRef {
            name: ":1.9".to_owned(),
            path: "/frame/1".to_owned(),
        };
        let pid = u32::MAX - 4;
        let owner = once_per(pid, &root);
        let settling = owner.done.get_or_try_init(|| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<(), ()>(())
        });
        let joiner = once_per(pid, &root);
        let waiter = OP_DEADLINE.scope(
            tokio::time::Instant::now() + Duration::from_millis(400),
            async {
                let joined =
                    within_half_budget(joiner.done.get_or_try_init(|| async { Ok::<(), ()>(()) }))
                        .await;
                (joined.is_none(), remaining_budget())
            },
        );
        tokio::select! {
            biased;
            _ = settling => panic!("the owner's settle finished before the waiter gave up"),
            (gave_up, left) = waiter => {
                assert!(gave_up, "the waiter ran its own settle instead of joining the owner's");
                assert_eq!(left, Duration::from_millis(200));
            }
        }
    }

    #[tokio::test]
    async fn each_window_of_a_pid_settles_once() {
        let window = |path: &str| RawObjectRef {
            name: ":1.7".to_owned(),
            path: path.to_owned(),
        };
        let pid = u32::MAX - 2;
        once_per(pid, &window("/frame/1"))
            .done
            .get_or_init(|| async {})
            .await;
        assert!(once_per(pid, &window("/frame/1")).done.initialized());
        assert!(
            !once_per(pid, &window("/frame/2")).done.initialized(),
            "a second window of a woken pid must still get its own settle"
        );
    }

    #[tokio::test]
    async fn a_settle_cut_short_is_retried_by_the_next_walk() {
        let root = RawObjectRef {
            name: ":1.8".to_owned(),
            path: "/frame/1".to_owned(),
        };
        let pid = u32::MAX - 3;
        let _ = once_per(pid, &root)
            .done
            .get_or_try_init(|| async { Err::<(), ()>(()) })
            .await;
        assert!(!once_per(pid, &root).done.initialized());
        let _ = once_per(pid, &root)
            .done
            .get_or_try_init(|| async { Ok::<(), ()>(()) })
            .await;
        assert!(once_per(pid, &root).done.initialized());
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_gets_the_full_settle_across_walks_and_is_then_final() {
        use tokio::time::Instant;
        let started = Instant::now();
        // A default 1 s walk waits just under half its budget and stays
        // pending, even when its last probe is within one poll of the settle.
        let cut_short = started + Duration::from_millis(490);
        assert!(matches!(
            poll_web_document(started, cut_short, || async { Some(false) }).await,
            Err(SettlePending::Chromium)
        ));
        tokio::time::sleep_until(started + CHROMIUM_TREE_SETTLE).await;
        let second = Instant::now();
        let until = second + Duration::from_millis(450);
        assert!(poll_web_document(started, until, || async { Some(false) })
            .await
            .is_ok());
        assert_eq!(
            second.elapsed(),
            Duration::ZERO,
            "the next walk waited again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_published_late_in_the_settle_is_still_waited_for() {
        let started = tokio::time::Instant::now();
        let published = Duration::from_millis(425);
        let until = started + CHROMIUM_TREE_SETTLE;
        assert!(poll_web_document(started, until, || async {
            Some(started.elapsed() >= published)
        })
        .await
        .is_ok());
        assert!(
            started.elapsed() >= published,
            "the walk started before the page"
        );
    }

    #[test]
    fn focus_log_tracks_latest_focused_object_per_bus_and_clears_on_blur() {
        let bus = ":9.test-focus-log";
        note_focus_event(bus, "/a", true);
        assert_eq!(
            focus_map().lock().unwrap().get(bus).map(String::as_str),
            Some("/a")
        );
        note_focus_event(bus, "/b", true);
        assert_eq!(
            focus_map().lock().unwrap().get(bus).map(String::as_str),
            Some("/b")
        );
        // A blur for a stale object must not erase the newer focus.
        note_focus_event(bus, "/a", false);
        assert_eq!(
            focus_map().lock().unwrap().get(bus).map(String::as_str),
            Some("/b")
        );
        note_focus_event(bus, "/b", false);
        assert!(focus_map().lock().unwrap().get(bus).is_none());
    }

    #[test]
    fn per_call_timeout_clamps_to_operation_deadline() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // No deadline in scope: the historical per-call timeout applies.
            assert_eq!(remaining_budget(), CALL_TIMEOUT);
            assert!(!deadline_passed());
            let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
            OP_DEADLINE
                .scope(deadline, async {
                    assert!(remaining_budget() <= Duration::from_millis(200));
                    // A call that would outlive the remaining budget is cut at
                    // the deadline, not at CALL_TIMEOUT.
                    let started = std::time::Instant::now();
                    let got = call(tokio::time::sleep(Duration::from_secs(10))).await;
                    assert!(got.is_none());
                    assert!(started.elapsed() < Duration::from_secs(2));
                    assert!(deadline_passed());
                    // Once the deadline has passed, calls short-circuit.
                    let started = std::time::Instant::now();
                    assert!(call(tokio::time::sleep(Duration::from_secs(10)))
                        .await
                        .is_none());
                    assert!(started.elapsed() < Duration::from_millis(50));
                })
                .await;
        });
    }

    #[test]
    fn bounded_for_returns_partial_via_on_timeout_when_work_ignores_deadline() {
        let started = std::time::Instant::now();
        let result: Result<&'static str> = bounded_for(
            Duration::from_millis(100),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("finished")
            },
            || Ok("partial"),
        );
        assert_eq!(result.unwrap(), "partial");
        // deadline + 500 ms backstop, well under the old 25 s.
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

#[cfg(test)]
mod unresponsive_tests {
    use super::{mark_unresponsive_until, still_unresponsive};
    use std::time::{Duration, Instant};

    #[test]
    fn a_pid_stays_unresponsive_only_while_its_probe_is_pending() {
        let pid = u32::MAX;
        let (end_probe, probe_ended) = tokio::sync::oneshot::channel::<()>();
        mark_unresponsive_until(pid, async move {
            let _ = probe_ended.await;
        });
        mark_unresponsive_until(pid, std::future::ready(()));
        assert!(still_unresponsive(pid));

        end_probe.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while still_unresponsive(pid) {
            assert!(Instant::now() < deadline, "the mark outlived its probe");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
