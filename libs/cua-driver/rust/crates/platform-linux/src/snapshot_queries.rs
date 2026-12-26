// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded, borrowed observation queries. No tasks outlive their snapshot.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    time::Duration,
};

use futures_util::{
    future::BoxFuture,
    stream::{self, FuturesUnordered},
    StreamExt,
};
use tokio::time::{timeout_at, Instant};

pub(crate) const SNAPSHOT_QUERY_CONCURRENCY: usize = 8;

/// Keep the existing pre-offset rule for unrealized or degenerate components.
pub(crate) fn plausible_raw_extents((x, y, w, h): (i32, i32, i32, i32)) -> bool {
    !(x == i32::MIN || y == i32::MIN || x < -16384 || y < -16384 || w <= 1 || h <= 1)
}

/// Keep original element indices while overlapping independent read-only calls.
/// The deadline covers the whole collection, including queued work. Dropping
/// this future drops every in-flight query; nothing is spawned or cached.
pub(crate) async fn collect_indexed<T, F>(
    queries: impl IntoIterator<Item = F>,
    deadline: Instant,
) -> Vec<(usize, T)>
where
    F: Future<Output = Option<(usize, T)>>,
{
    let pending = stream::iter(queries).buffer_unordered(SNAPSHOT_QUERY_CONCURRENCY);
    futures_util::pin_mut!(pending);
    let mut collected = Vec::new();
    while Instant::now() < deadline {
        match timeout_at(deadline, pending.next()).await {
            Ok(Some(Some(value))) => collected.push(value),
            Ok(Some(None)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    collected.sort_unstable_by_key(|(index, _)| *index);
    collected
}

/// How long one read may take, queueing included, before fewer reads overlap.
const READ_AHEAD_LATENCY: Duration = Duration::from_millis(250);

/// Past this, the application has stalled. Reads queued behind the stall
/// would run out their per-call timeouts without having had a fair chance.
const READ_AHEAD_STALL: Duration = Duration::from_secs(1);

/// Overlaps the reads of an ordered walk that discovers its next items as it
/// goes. The walk names the items it will probably want next, and then takes
/// each result by key in its own order, so the order in which replies arrive
/// never shows. Lives and dies with one walk: nothing is spawned or cached.
///
/// Reads must not be left waiting unpolled. The D-Bus connection hands every
/// pending call every reply through a short queue, so one idle call stops the
/// others from being answered. A walk that awaits anything else while reads
/// are in flight does it through [`ReadAhead::alongside`].
pub(crate) struct ReadAhead<'a, T> {
    in_flight: FuturesUnordered<BoxFuture<'a, (u64, Duration, T)>>,
    done: HashMap<u64, (Duration, T)>,
    started: HashSet<u64>,
    width: usize,
}

impl<'a, T: Send + 'a> ReadAhead<'a, T> {
    /// The first read runs alone; its duration decides how many may overlap.
    pub(crate) fn new() -> Self {
        Self {
            in_flight: FuturesUnordered::new(),
            done: HashMap::new(),
            started: HashSet::new(),
            width: 1,
        }
    }

    /// How many upcoming items are worth starting besides the current one.
    pub(crate) fn lookahead(&self) -> usize {
        self.width - 1
    }

    /// Whether an upcoming item may start now without exceeding the overlap.
    pub(crate) fn has_room(&self) -> bool {
        self.in_flight.len() < self.width
    }

    /// Start reading `key`, unless that read already started.
    pub(crate) fn start(&mut self, key: u64, read: impl Future<Output = T> + Send + 'a) {
        if self.started.insert(key) {
            self.in_flight.push(Box::pin(async move {
                let started = Instant::now();
                let value = read.await;
                (key, started.elapsed(), value)
            }));
        }
    }

    /// The result of `key`, once. `None` when that read was never started.
    pub(crate) async fn take(&mut self, key: u64) -> Option<T> {
        while !self.done.contains_key(&key) {
            let (key, took, value) = self.in_flight.next().await?;
            self.done.insert(key, (took, value));
        }
        let (took, value) = self.done.remove(&key)?;
        self.started.remove(&key);
        let fits = READ_AHEAD_LATENCY.as_micros() / took.as_micros().max(1);
        self.width = (fits as usize).clamp(1, SNAPSHOT_QUERY_CONCURRENCY);
        if took >= READ_AHEAD_STALL {
            self.in_flight = FuturesUnordered::new();
            self.done.clear();
            self.started.clear();
        }
        Some(value)
    }

    /// Await `work` while the reads in flight keep going.
    pub(crate) async fn alongside<W: Future>(&mut self, work: W) -> W::Output {
        futures_util::pin_mut!(work);
        while !self.in_flight.is_empty() {
            tokio::select! {
                biased;
                output = &mut work => return output,
                Some((key, took, value)) = self.in_flight.next() => {
                    self.done.insert(key, (took, value));
                }
            }
        }
        work.await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        collect_indexed, plausible_raw_extents, ReadAhead, READ_AHEAD_STALL,
        SNAPSHOT_QUERY_CONCURRENCY,
    };
    use std::{
        cell::Cell,
        future::pending,
        rc::Rc,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    use tokio::time::{sleep, timeout, Instant};

    struct Active(Rc<Cell<usize>>);

    impl Drop for Active {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    #[test]
    fn raw_extent_acceptance_is_unchanged_before_coordinate_offsets() {
        for raw in [
            (i32::MIN, 0, 10, 10),
            (0, i32::MIN, 10, 10),
            (-16385, 0, 10, 10),
            (0, -16385, 10, 10),
            (0, 0, 1, 10),
            (0, 0, 10, 1),
            (0, 0, -1, 10),
        ] {
            assert!(!plausible_raw_extents(raw), "{raw:?}");
        }
        for raw in [(0, 0, 2, 2), (-16384, 0, 2, 2), (0, -16384, 2, 2)] {
            assert!(plausible_raw_extents(raw), "{raw:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn preserves_original_indices_despite_out_of_order_completion_and_omissions() {
        let completed = Rc::new(Cell::new(0));
        let queries = [19, 3, 41, 7].into_iter().map(|index| {
            let completed = completed.clone();
            async move {
                sleep(Duration::from_millis(index as u64)).await;
                completed.set(completed.get() + 1);
                (index != 7).then_some((index, index * 2))
            }
        });
        let result = collect_indexed(queries, Instant::now() + Duration::from_secs(1)).await;
        assert_eq!(result, [(3, 6), (19, 38), (41, 82)]);
        assert_eq!(completed.get(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrency_is_bounded_and_queued_work_is_not_started_after_deadline() {
        let active = Rc::new(Cell::new(0));
        let started = Rc::new(Cell::new(0));
        let queries = (0..100).map(|index| {
            let (active, started) = (active.clone(), started.clone());
            async move {
                started.set(started.get() + 1);
                active.set(active.get() + 1);
                assert!(active.get() <= SNAPSHOT_QUERY_CONCURRENCY);
                let _guard = Active(active);
                pending::<()>().await;
                Some((index, ()))
            }
        });
        let result = collect_indexed(queries, Instant::now() + Duration::from_secs(1)).await;
        assert!(result.is_empty());
        assert_eq!(started.get(), SNAPSHOT_QUERY_CONCURRENCY);
        assert_eq!(active.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn retains_completed_values_when_sibling_queries_stall() {
        let active = Rc::new(Cell::new(0));
        let queries = (0..20).map(|index| {
            let active = active.clone();
            async move {
                active.set(active.get() + 1);
                let _guard = Active(active);
                if index % 2 == 0 {
                    pending::<()>().await;
                }
                sleep(Duration::from_millis(1)).await;
                Some((index, index))
            }
        });
        let result = collect_indexed(queries, Instant::now() + Duration::from_secs(1)).await;
        assert_eq!(
            result,
            (1..14).step_by(2).map(|i| (i, i)).collect::<Vec<_>>()
        );
        assert_eq!(active.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn caller_cancellation_drops_every_borrowed_query() {
        let active = Rc::new(Cell::new(0));
        let queries = (0..20).map(|index| {
            let active = active.clone();
            async move {
                active.set(active.get() + 1);
                let _guard = Active(active);
                pending::<()>().await;
                Some((index, ()))
            }
        });
        let result = timeout(
            Duration::from_secs(1),
            collect_indexed(queries, Instant::now() + Duration::from_secs(20)),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(active.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_deadline_does_not_poll_any_query() {
        let queries = std::iter::once(async {
            panic!("expired work must not start");
            #[allow(unreachable_code)]
            Some((0, ()))
        });
        assert!(collect_indexed(queries, Instant::now()).await.is_empty());
    }

    async fn after(millis: u64, value: u64) -> u64 {
        sleep(Duration::from_millis(millis)).await;
        value
    }

    /// A walker that has seen one quick read, so later ones may overlap.
    async fn warmed_up() -> ReadAhead<'static, u64> {
        let mut ahead = ReadAhead::new();
        assert_eq!(ahead.lookahead(), 0, "the first read runs alone");
        ahead.start(0, after(1, 0));
        assert_eq!(ahead.take(0).await, Some(0));
        assert_eq!(ahead.lookahead(), SNAPSHOT_QUERY_CONCURRENCY - 1);
        ahead
    }

    #[tokio::test(start_paused = true)]
    async fn read_ahead_overlaps_reads_and_returns_them_in_the_walks_order() {
        let mut ahead = warmed_up().await;
        let begun = Instant::now();
        // The first asked for is the last to answer.
        for key in 1..=8 {
            assert!(ahead.has_room());
            ahead.start(key, after(90 - key * 10, key * 100));
        }
        assert!(!ahead.has_room());
        for key in 1..=8 {
            assert_eq!(ahead.take(key).await, Some(key * 100));
        }
        assert_eq!(begun.elapsed(), Duration::from_millis(80));
        assert_eq!(ahead.take(1).await, None, "a result is handed out once");
    }

    #[tokio::test(start_paused = true)]
    async fn read_ahead_starts_each_item_once() {
        let mut ahead = warmed_up().await;
        let reads = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let reads = reads.clone();
            ahead.start(1, async move {
                reads.fetch_add(1, Ordering::Relaxed);
                7
            });
        }
        assert_eq!(ahead.take(1).await, Some(7));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn read_ahead_narrows_for_a_slow_application() {
        let mut ahead = warmed_up().await;
        ahead.start(1, after(100, 1));
        ahead.take(1).await;
        assert_eq!(ahead.lookahead(), 1);
        ahead.start(2, after(300, 2));
        ahead.take(2).await;
        assert_eq!(ahead.lookahead(), 0);
        ahead.start(3, after(5, 3));
        ahead.take(3).await;
        assert_eq!(ahead.lookahead(), SNAPSHOT_QUERY_CONCURRENCY - 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_discards_the_reads_queued_behind_it() {
        let mut ahead = warmed_up().await;
        ahead.start(1, after(READ_AHEAD_STALL.as_millis() as u64, 1));
        ahead.start(2, after(5, 2));
        ahead.start(3, pending());
        assert_eq!(ahead.take(1).await, Some(1));
        assert_eq!(ahead.lookahead(), 0);
        // Both are asked again, now that the application answers.
        assert_eq!(ahead.take(2).await, None);
        ahead.start(3, after(5, 33));
        assert_eq!(ahead.take(3).await, Some(33));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_keep_going_while_the_walk_waits_for_something_else() {
        let mut ahead = warmed_up().await;
        ahead.start(1, after(20, 1));
        ahead.start(2, after(40, 2));
        assert_eq!(ahead.alongside(after(50, 9)).await, 9);
        let begun = Instant::now();
        assert_eq!(ahead.take(1).await, Some(1));
        assert_eq!(ahead.take(2).await, Some(2));
        assert_eq!(begun.elapsed(), Duration::ZERO);
        // With nothing in flight it is a plain await.
        assert_eq!(ahead.alongside(after(5, 4)).await, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_walk_drops_its_reads() {
        let mut ahead = warmed_up().await;
        let held = Arc::new(());
        for key in 1..=4 {
            let held = held.clone();
            ahead.start(key, async move {
                pending::<()>().await;
                drop(held);
                key
            });
        }
        let waited = timeout(Duration::from_secs(1), ahead.take(1)).await;
        assert!(waited.is_err());
        assert_eq!(Arc::strong_count(&held), 5);
        drop(ahead);
        assert_eq!(Arc::strong_count(&held), 1);
    }
}
