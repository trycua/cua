// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Main-thread (`harness = false`) regression test verifying that:
//! 1. `platform_macos::run_main_runloop()` pumps `CFRunLoopGetMain()` and
//!    `_dispatch_main_q` on OS thread 0 without initializing `NSApp`.
//! 2. Calling `platform_macos::events::watch` from the main thread returns
//!    immediately without deadlocking.
//! 3. Calling `platform_macos::events::watch` while the main run loop is not
//!    running fails fast without marking `desktop()` connected.
//! 4. Rapid alternating and concurrent `events::watch(pid_a)` / `watch(pid_b)`
//!    cycles complete cleanly with `_dispatch_main_q` active and responsive.
//! 5. Tearing down an active `AXObserver` while `_dispatch_main_q` is blocked
//!    longer than `MAIN_QUEUE_DETACH_TIMEOUT` returns cleanly without
//!    finalizing off-thread, completes finalization on OS thread 0 once
//!    unblocked, and allows subsequent attach/detach cycles to succeed.
//! 6. `platform_macos::stop_main_runloop()` exits `run_main_runloop()` cleanly.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    native::run();
}

#[cfg(target_os = "macos")]
mod native {
    use cua_driver_core::desktop_state::{desktop, Window};
    use objc2_foundation::MainThreadMarker;
    use std::ffi::c_void;
    use std::process::{Child, Command};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    };
    use std::thread;
    use std::time::{Duration, Instant};

    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *const c_void;
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_sleeper() -> ChildGuard {
        ChildGuard(
            Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn /bin/sleep target process"),
        )
    }

    unsafe extern "C" fn run_boxed<F: FnOnce()>(ctx: *mut c_void) {
        let work = unsafe { Box::from_raw(ctx.cast::<F>()) };
        work();
    }

    fn dispatch_main_async<F: FnOnce() + Send + 'static>(work: F) {
        let ctx = Box::into_raw(Box::new(work)).cast::<c_void>();
        unsafe {
            dispatch_async_f(
                &raw const _dispatch_main_q as *const c_void,
                ctx,
                run_boxed::<F>,
            );
        }
    }

    fn dispatch_main_sync<F, T>(timeout: Duration, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        dispatch_main_async(move || {
            let _ = tx.send(work());
        });
        rx.recv_timeout(timeout)
            .expect("main dispatch queue barrier timed out")
    }

    struct StopMainOnDrop;

    impl Drop for StopMainOnDrop {
        fn drop(&mut self) {
            platform_macos::stop_main_runloop();
        }
    }

    pub fn run() {
        assert!(
            MainThreadMarker::new().is_some(),
            "ax_observer_main_runloop must execute on OS thread 0"
        );
        let main_thread_id = thread::current().id();
        let trusted = unsafe { platform_macos::ax::bindings::AXIsProcessTrusted() };

        // Self-deadlock guard on thread 0 before the run loop starts.
        let started = Instant::now();
        platform_macos::events::watch(Window {
            pid: std::process::id(),
            id: 0,
        });
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "watch on main thread blocked: {:?}",
            started.elapsed()
        );

        // Off-main watch/subscribe before run_main_runloop() starts must fail fast and stay disconnected.
        let before_started = Instant::now();
        thread::spawn(|| {
            let pid = std::process::id();
            platform_macos::events::watch(Window { pid, id: 0 });
            assert!(!desktop().feed(
                "cua-ax-events-pre",
                pid,
                Duration::from_secs(5),
                move |ready| platform_macos::events::subscribe_for_test(pid, ready),
            ));
        })
        .join()
        .unwrap();
        assert!(
            before_started.elapsed() < Duration::from_millis(500),
            "watch without active main run loop blocked: {:?}",
            before_started.elapsed()
        );
        assert!(
            !desktop().snapshot().connected,
            "desktop must stay disconnected before run_main_runloop starts"
        );

        let worker = thread::spawn(move || {
            let _stop_on_exit = StopMainOnDrop;
            // Confirm `run_main_runloop()` entered and drains `_dispatch_main_q`
            // on OS thread 0 without initializing `NSApp`.
            let (ran_on, ns_app_is_null) = dispatch_main_sync(Duration::from_secs(5), || {
                let is_null = unsafe { (&raw const NSApp).read_volatile().is_null() };
                (thread::current().id(), is_null)
            });
            assert_eq!(ran_on, main_thread_id, "block did not execute on thread 0");
            assert!(ns_app_is_null, "run_main_runloop must not initialize NSApp");

            let child_a = spawn_sleeper();
            let child_b = spawn_sleeper();
            let pid_a = child_a.0.id();
            let pid_b = child_b.0.id();

            let stress_started = Instant::now();
            const ALTERNATING_ROUNDS: usize = 50;
            for i in 0..ALTERNATING_ROUNDS {
                platform_macos::events::watch(Window { pid: pid_a, id: 0 });
                platform_macos::events::watch(Window { pid: pid_b, id: 0 });
                if i % 10 == 0 {
                    let ping = dispatch_main_sync(Duration::from_secs(2), move || i);
                    assert_eq!(ping, i);
                }
            }

            // Exercise early-abort / retry handling through `subscribe_for_test`
            // (which stops before attaching when required notifications cannot
            // register, e.g. without an Accessibility TCC grant or against a
            // non-AX `/bin/sleep` target).
            let feed_subscribe = |pid: u32| {
                let _ =
                    desktop().feed("cua-ax-events", pid, Duration::from_secs(2), move |ready| {
                        platform_macos::events::subscribe_for_test(pid, ready);
                    });
            };
            const SUBSCRIBE_ROUNDS: usize = 50;
            for i in 0..SUBSCRIBE_ROUNDS {
                feed_subscribe(pid_a);
                feed_subscribe(pid_b);
                if i % 10 == 0 {
                    let ping = dispatch_main_sync(Duration::from_secs(2), move || i);
                    assert_eq!(ping, i);
                }
            }

            // Concurrent switches across two threads must serialize cleanly.
            const CONCURRENT_PER_THREAD: usize = 20;
            let t1 = thread::spawn(move || {
                for _ in 0..CONCURRENT_PER_THREAD {
                    platform_macos::events::watch(Window { pid: pid_a, id: 0 });
                    feed_subscribe(pid_a);
                }
            });
            let t2 = thread::spawn(move || {
                for _ in 0..CONCURRENT_PER_THREAD {
                    platform_macos::events::watch(Window { pid: pid_b, id: 0 });
                    feed_subscribe(pid_b);
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();

            // Drain any pending/finalizing observer from the subscribe rounds.
            let _ = desktop().feed("cua-ax-events-drain", 0, Duration::from_secs(2), |_| {});
            dispatch_main_sync(Duration::from_secs(2), || {});

            // Exercise the real `CFRunLoopAddSource` / `CFRunLoopRemoveSource` /
            // `CFRunLoopSourceInvalidate` / `ACTIVE_OBSERVER` lifecycle across
            // 100 alternating and 40 concurrent `attach_observer_for_test` calls
            // (which attaches even without an Accessibility TCC grant).
            let alt_finalized_before = platform_macos::events::finalized_count_for_test();
            let alt_attached = Arc::new(AtomicUsize::new(0));
            for i in 0..SUBSCRIBE_ROUNDS {
                for pid in [pid_a, pid_b] {
                    let count = Arc::clone(&alt_attached);
                    let connected = desktop().feed(
                        "cua-ax-attach",
                        pid,
                        Duration::from_secs(2),
                        move |ready| {
                            assert!(
                                platform_macos::events::attach_observer_for_test(pid, ready),
                                "alternating attach round {i} returned false"
                            );
                            count.fetch_add(1, Ordering::AcqRel);
                        },
                    );
                    assert!(connected, "alternating attach round {i} failed to connect");
                }
                if i % 10 == 0 {
                    let ping = dispatch_main_sync(Duration::from_secs(2), move || i);
                    assert_eq!(ping, i);
                }
            }
            let _ = desktop().feed("cua-ax-attach-drain", 0, Duration::from_secs(2), |_| {});
            dispatch_main_sync(Duration::from_secs(2), || {});
            assert_eq!(
                alt_attached.load(Ordering::Acquire),
                SUBSCRIBE_ROUNDS * 2,
                "every alternating attach call must install an observer"
            );
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                alt_finalized_before + (SUBSCRIBE_ROUNDS * 2) as u64,
                "every alternating attached observer must finalize exactly once on thread 0"
            );
            assert_eq!(platform_macos::events::pending_finalizers_for_test(), 0);

            let conc_finalized_before = platform_macos::events::finalized_count_for_test();
            let conc_attached = Arc::new(AtomicUsize::new(0));
            let c1 = Arc::clone(&conc_attached);
            let at1 = thread::spawn(move || {
                for _ in 0..CONCURRENT_PER_THREAD {
                    let count = Arc::clone(&c1);
                    let _ = desktop().feed(
                        "cua-ax-attach-a",
                        pid_a,
                        Duration::from_secs(2),
                        move |ready| {
                            assert!(
                                platform_macos::events::attach_observer_for_test(pid_a, ready),
                                "concurrent attach (pid_a) returned false"
                            );
                            count.fetch_add(1, Ordering::AcqRel);
                        },
                    );
                }
            });
            let c2 = Arc::clone(&conc_attached);
            let at2 = thread::spawn(move || {
                for _ in 0..CONCURRENT_PER_THREAD {
                    let count = Arc::clone(&c2);
                    let _ = desktop().feed(
                        "cua-ax-attach-b",
                        pid_b,
                        Duration::from_secs(2),
                        move |ready| {
                            assert!(
                                platform_macos::events::attach_observer_for_test(pid_b, ready),
                                "concurrent attach (pid_b) returned false"
                            );
                            count.fetch_add(1, Ordering::AcqRel);
                        },
                    );
                }
            });
            at1.join().unwrap();
            at2.join().unwrap();
            let _ = desktop().feed("cua-ax-attach-drain", 0, Duration::from_secs(2), |_| {});
            dispatch_main_sync(Duration::from_secs(2), || {});
            let conc_count = conc_attached.load(Ordering::Acquire);
            assert!(
                conc_count > 0 && conc_count <= CONCURRENT_PER_THREAD * 2,
                "unexpected concurrent attach count: {conc_count}"
            );
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                conc_finalized_before + conc_count as u64,
                "every concurrent attached observer must finalize exactly once on thread 0"
            );
            assert_eq!(platform_macos::events::pending_finalizers_for_test(), 0);
            assert!(!desktop().snapshot().connected);

            // Self-deadlock guard while the main run loop is actively pumping.
            dispatch_main_sync(Duration::from_secs(2), move || {
                platform_macos::events::watch(Window { pid: pid_a, id: 0 });
            });

            // Wait for any active observer to stop cleanly on the active main run loop.
            let _ = desktop().feed("cua-ax-events-drain", 0, Duration::from_secs(2), |_| {});
            dispatch_main_sync(Duration::from_secs(2), || {});

            // Without an Accessibility grant, `subscribe_for_test` must not
            // report connected or stall teardown.
            if !trusted {
                let connected = desktop().feed(
                    "cua-ax-events-untrusted",
                    pid_a,
                    Duration::from_secs(2),
                    move |ready| platform_macos::events::subscribe_for_test(pid_a, ready),
                );
                assert!(!connected);
                assert!(!desktop().snapshot().connected);
                let _ = desktop().feed("cua-ax-events-drain", 0, Duration::from_secs(2), |_| {});
                dispatch_main_sync(Duration::from_secs(2), || {});
            }

            // Stalled-main-queue teardown regression: block `_dispatch_main_q`
            // longer than `MAIN_QUEUE_DETACH_TIMEOUT` while tearing down an
            // active observer, verify teardown returns cleanly without
            // finalizing off-thread, completes on thread 0 once unblocked, and
            // allows subsequent attach/detach cycles to succeed. Uses
            // `attach_observer_for_test` because `subscribe` no longer parks an
            // unsubscribed observer when required notifications cannot register.
            let detach_timeout = platform_macos::events::MAIN_QUEUE_DETACH_TIMEOUT_FOR_TEST;
            let finalized_before = platform_macos::events::finalized_count_for_test();
            let (stalled_exited_tx, stalled_exited_rx) = mpsc::sync_channel::<()>(1);
            let _ = desktop().feed(
                "cua-ax-events-stall",
                pid_a,
                Duration::from_secs(2),
                move |ready| {
                    assert!(
                        platform_macos::events::attach_observer_for_test(pid_a, ready),
                        "stalled teardown test observer failed to attach"
                    );
                    let _ = stalled_exited_tx.try_send(());
                },
            );
            assert!(
                stalled_exited_rx.try_recv().is_err(),
                "observer exited before stalled teardown test began"
            );
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                finalized_before
            );

            let (stall_entered_tx, stall_entered_rx) = mpsc::sync_channel::<()>(1);
            let (stall_release_tx, stall_release_rx) = mpsc::sync_channel::<()>(1);
            let stall_started = Instant::now();
            dispatch_main_async(move || {
                let _ = stall_entered_tx.send(());
                let _ = stall_release_rx.recv_timeout(Duration::from_secs(5));
            });
            stall_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("stall block did not begin on thread 0");

            let teardown_started = Instant::now();
            let _ = desktop().feed(
                "cua-ax-events-stall-stop",
                0,
                Duration::from_secs(2),
                |_| {},
            );
            let teardown_elapsed = teardown_started.elapsed();
            assert!(
                teardown_elapsed + Duration::from_millis(25) >= detach_timeout,
                "stalled teardown returned too early: {teardown_elapsed:?} < {detach_timeout:?}"
            );
            assert!(
                teardown_elapsed < Duration::from_secs(2),
                "stalled teardown blocked past detach timeout: {teardown_elapsed:?}"
            );
            assert!(
                stalled_exited_rx.try_recv().is_ok(),
                "observer thread must return cleanly after detach timeout"
            );
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                finalized_before,
                "observer must not be finalized while _dispatch_main_q is blocked"
            );
            assert_eq!(
                platform_macos::events::pending_finalizers_for_test(),
                1,
                "deferred observer finalizer must be counted while queued on thread 0"
            );

            // Keep `_dispatch_main_q` stalled past 700ms total before unblocking.
            let hold_remaining = Duration::from_millis(750).saturating_sub(stall_started.elapsed());
            if !hold_remaining.is_zero() {
                thread::sleep(hold_remaining);
            }
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                finalized_before,
                "observer finalizer must wait until _dispatch_main_q unblocks"
            );

            let _ = stall_release_tx.send(());
            let barrier_thread =
                dispatch_main_sync(Duration::from_secs(2), || thread::current().id());
            assert_eq!(barrier_thread, main_thread_id);
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                finalized_before + 1,
                "deferred observer finalizer must complete on thread 0 once unblocked"
            );
            assert_eq!(
                platform_macos::events::pending_finalizers_for_test(),
                0,
                "pending finalizer count must return to zero once drained"
            );

            // Subsequent attach/detach must succeed and finalize on thread 0.
            let post_before = platform_macos::events::finalized_count_for_test();
            let (post_exited_tx, post_exited_rx) = mpsc::sync_channel::<()>(1);
            let _ = desktop().feed(
                "cua-ax-events-post-stall",
                pid_b,
                Duration::from_secs(2),
                move |ready| {
                    assert!(
                        platform_macos::events::attach_observer_for_test(pid_b, ready),
                        "post-stall observer failed to attach"
                    );
                    let _ = post_exited_tx.try_send(());
                },
            );
            assert!(
                post_exited_rx.try_recv().is_err(),
                "subsequent observer failed to stay active after stall recovery"
            );
            let _ = desktop().feed(
                "cua-ax-events-post-stall-stop",
                0,
                Duration::from_secs(2),
                |_| {},
            );
            assert!(post_exited_rx.try_recv().is_ok());
            assert_eq!(
                platform_macos::events::finalized_count_for_test(),
                post_before + 1,
                "subsequent observer must finalize cleanly on thread 0"
            );

            drop(child_a);
            drop(child_b);

            let elapsed = stress_started.elapsed();
            // Flush prior main-queue work; `_stop_on_exit` calls
            // `platform_macos::stop_main_runloop()` cleanly on return.
            dispatch_main_sync(Duration::from_secs(2), || {});
            elapsed
        });

        platform_macos::run_main_runloop();
        let elapsed = worker.join().expect("worker thread panicked");

        // After `run_main_runloop()` exits, `watch` and `subscribe` must fail fast again.
        let after_started = Instant::now();
        thread::spawn(|| {
            let pid = std::process::id();
            platform_macos::events::watch(Window { pid, id: 0 });
            assert!(!desktop().feed(
                "cua-ax-events-post",
                pid,
                Duration::from_secs(5),
                move |ready| platform_macos::events::subscribe_for_test(pid, ready),
            ));
        })
        .join()
        .unwrap();
        assert!(
            after_started.elapsed() < Duration::from_secs(2),
            "watch after run_main_runloop exit blocked: {:?}",
            after_started.elapsed()
        );
        assert!(
            !desktop().snapshot().connected,
            "desktop must be disconnected after run_main_runloop exits"
        );

        println!(
            "ax_observer_main_runloop: passed (trusted={trusted}, alternating=100, concurrent=40, attach_alternating=100, attach_concurrent=40, elapsed={elapsed:?})"
        );
    }
}
