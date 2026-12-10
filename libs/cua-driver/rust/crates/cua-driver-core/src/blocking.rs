// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Run synchronous work that may block for seconds from code that can be
//! called on an async runtime worker.
//!
//! Some cleanup must stay synchronous for its callers (session-end hooks
//! report their result before `end_session` returns), yet it walks a browser's
//! accessibility tree and waits for the browser's UI, which takes seconds.
//! Running that inline on a Tokio worker parks the worker inside the call.
//! The other workers sleep until new work is scheduled for them, and new work
//! arrives only through the I/O and timer driver, which an idle worker turns
//! while it waits. With the busy worker gone, no worker may be turning it, so
//! every socket in the daemon stops making progress: a standalone daemon
//! stops accepting connections and its `status` probe times out.

/// Run `work` on this thread without holding up the async runtime.
///
/// On a multi-thread Tokio runtime, the calling worker hands its scheduler
/// over to another thread for the duration ([`tokio::task::block_in_place`]),
/// so the other tasks, timers and sockets keep running. Outside a runtime, on
/// a blocking-pool thread, and on a current-thread runtime (where nothing can
/// be handed over) it simply runs `work`.
pub fn run_blocking_section<T>(work: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_thread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

#[cfg(test)]
mod tests {
    use super::run_blocking_section;
    use std::time::{Duration, Instant};

    /// Blocks the only worker of a multi-thread runtime for `block`, then
    /// returns how long a timer task spawned meanwhile took to finish.
    fn timer_latency_while_blocking(block: Duration, use_section: bool) -> Duration {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let blocker = tokio::spawn(async move {
                let _ = entered_tx.send(());
                let sleep = move || std::thread::sleep(block);
                if use_section {
                    run_blocking_section(sleep);
                } else {
                    sleep();
                }
            });
            entered_rx.await.unwrap();
            let started = Instant::now();
            tokio::spawn(tokio::time::sleep(Duration::from_millis(10)))
                .await
                .unwrap();
            let latency = started.elapsed();
            blocker.await.unwrap();
            latency
        })
    }

    #[test]
    fn inline_blocking_on_the_only_worker_stalls_the_runtime() {
        // The failure the section prevents: without it, a timer task waits
        // for the blocking call to finish.
        let latency = timer_latency_while_blocking(Duration::from_millis(1500), false);
        assert!(latency >= Duration::from_millis(1000), "{latency:?}");
    }

    #[test]
    fn a_blocking_section_keeps_the_runtime_running() {
        let latency = timer_latency_while_blocking(Duration::from_millis(1500), true);
        assert!(latency < Duration::from_millis(1000), "{latency:?}");
    }

    #[test]
    fn runs_inline_without_a_multi_thread_runtime() {
        assert_eq!(run_blocking_section(|| 7), 7);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(async { run_blocking_section(|| 8) }), 8);
    }
}
