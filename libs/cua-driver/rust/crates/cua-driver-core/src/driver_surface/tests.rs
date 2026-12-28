// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::authorization::PermissionMode;
use crate::session_authorization::SessionModeCeiling;
use serde_json::json;

fn surface() -> Arc<DriverSurface> {
    surface_with_registry(registry)
}

fn surface_with_registry(build: impl FnOnce() -> ToolRegistry) -> Arc<DriverSurface> {
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [PermissionMode::Standard],
        false,
        Duration::from_secs(60),
        Duration::from_secs(30),
    )
    .unwrap();
    let authorization = Arc::new(SessionAuthorizationRegistry::with_ceiling(ceiling));
    let context = authorization
        .compatibility_context(PermissionMode::Standard, None)
        .unwrap();
    DriverSurface::open(authorization, context, None, build)
}

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register_recording_tools();
    registry.register_session_tools();
    registry
}

fn context(surface: &DriverSurface) -> &EffectiveAuthorizationContext {
    &surface.generation.as_ref().unwrap().context
}

#[tokio::test]
async fn authorized_dispatch_refreshes_only_the_runtime_private_activity_key() {
    let runtime = surface();
    let public = "runtime-activity-refresh";
    let internal = context(&runtime).runtime_session_key(public);
    let prefix = context(&runtime).runtime_scope().prefix().to_owned();

    runtime
        .invoke("start_session", json!({"session": public}))
        .await
        .unwrap();
    assert!(crate::session::has_session_activity(&internal));
    assert!(!crate::session::has_session_activity(public));

    std::thread::sleep(Duration::from_millis(20));
    let idle_before_refresh = crate::session::session_idle_duration(&internal).unwrap();
    runtime
        .invoke("start_session", json!({"session": public}))
        .await
        .unwrap();
    let idle_after_refresh = crate::session::session_idle_duration(&internal).unwrap();
    assert!(
        idle_after_refresh < idle_before_refresh,
        "authorized traffic must reset the private idle clock: before={idle_before_refresh:?} after={idle_after_refresh:?} ended={}",
        crate::session::is_session_ended(&internal)
    );
    let evicted = crate::session::evict_idle_with_prefix(idle_before_refresh, &prefix);
    assert!(
        !evicted.contains(&internal),
        "continuous authorized traffic must refresh the private idle clock"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn idle_eviction_finalizes_the_owning_runtime_recording() {
    let runtime = surface();
    let public = "runtime-recording-idle";
    let internal = context(&runtime).runtime_session_key(public);
    let prefix = context(&runtime).runtime_scope().prefix().to_owned();
    runtime
        .invoke("start_session", json!({"session": public}))
        .await
        .unwrap();
    let output = tempfile::tempdir().unwrap();
    let started = runtime
        .invoke(
            "start_recording",
            json!({
                "session": public,
                "output_dir": output.path(),
                "record_video": false,
            }),
        )
        .await
        .unwrap();
    assert_ne!(started.is_error, Some(true));
    assert!(runtime.registry.recording.current_state().enabled);

    let evicted = crate::session::evict_idle_with_prefix(Duration::ZERO, &prefix);
    assert!(evicted.contains(&internal));
    for _ in 0..100 {
        if !runtime.registry.recording.current_state().enabled {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !runtime.registry.recording.current_state().enabled,
        "session-end hook must finalize recording after idle eviction"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn incomplete_end_keeps_trusted_authorization_live_for_cleanup_retry() {
    let runtime = surface();
    let public_session = "runtime-end-cleanup-retry";
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_hook = attempts.clone();
    let runtime_prefix = context(&runtime).runtime_scope().prefix().to_owned();
    let owned = runtime_prefix.clone();
    let _hook = crate::session::register_scoped_fallible_session_end_hook(
        "runtime-end-cleanup-retry-test",
        move |ended| {
            if ended.starts_with(&owned) && attempts_for_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("synthetic first-attempt failure".into())
            } else {
                Ok(())
            }
        },
    );
    let session = runtime
        .create_trusted_session(DelegatedSessionRequest {
            public_session: public_session.into(),
            transport_session: "runtime-end-cleanup-retry-transport".into(),
            mode: PermissionMode::Standard,
            ttl: Duration::from_secs(60),
            idle_ttl: Duration::from_secs(30),
            capability_manifest: None,
        })
        .unwrap();

    let started = session.invoke("start_session", json!({})).await.unwrap();
    assert_ne!(started.is_error, Some(true));
    let started_sessions = crate::session::list_session_snapshots_with_prefix(
        &runtime_prefix,
        Duration::from_secs(300),
    );
    assert_eq!(started_sessions.len(), 1, "{started_sessions:?}");

    let first_end = session.invoke("end_session", json!({})).await.unwrap();
    assert_eq!(
        first_end.is_error,
        Some(true),
        "result={first_end:?} started={started_sessions:?} attempts={}",
        attempts.load(Ordering::SeqCst)
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let retried_end = session.invoke("end_session", json!({})).await.unwrap();
    assert_ne!(retried_end.is_error, Some(true));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    let after_end = session.invoke("list_sessions", json!({})).await.unwrap();
    assert_eq!(
        after_end
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/refusal/code"))
            .and_then(Value::as_str),
        Some("authorization_revoked")
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn awaiting_permissions_refuses_before_dispatch_and_never_reopens_a_closed_runtime() {
    let runtime = surface();
    runtime.set_awaiting_permissions(true);
    let pending = runtime
        .invoke("list_sessions", json!({}))
        .await
        .expect("an awaiting runtime answers");
    assert_eq!(
        pending
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/refusal/code")),
        Some(&json!("permissions_pending"))
    );
    assert!(runtime.is_running(), "awaiting is not closed");
    assert!(
        runtime.tools_list().unwrap().is_some(),
        "inventory stays reachable"
    );

    runtime.shutdown().await;
    runtime.set_awaiting_permissions(false);
    assert!(!runtime.is_running());
    assert!(runtime.tools_list().unwrap().is_none());
    assert!(runtime.invoke("list_sessions", json!({})).await.is_none());
}

#[tokio::test]
async fn shutdown_stops_maintenance() {
    let runtime = surface();
    // The maintenance thread owns the only receiver, so sends fail once it
    // exits. This proves the thread stopped; it cannot distinguish the join
    // from the thread's own prompt exit after the stop signal.
    let probe = runtime
        .maintenance
        .lock()
        .unwrap()
        .as_ref()
        .expect("runtime creation starts lifecycle maintenance")
        .stop
        .clone();

    runtime.shutdown().await;

    assert!(runtime.maintenance.lock().unwrap().is_none());
    assert!(
        probe.send(()).is_err(),
        "lifecycle maintenance is still running after shutdown"
    );
}

#[tokio::test]
async fn shutdown_finalizes_a_recording_no_session_owns() {
    let runtime = surface();
    let output = tempfile::tempdir().unwrap();
    let recording = &runtime.registry.recording;
    recording
        .start(output.path().to_str().unwrap(), false, None)
        .unwrap();

    runtime.shutdown().await;

    assert!(!recording.current_state().enabled);
}

async fn assert_idle_eviction_runs_async_cleanup(public: &str, create_outside_runtime: bool) {
    let runtime = if create_outside_runtime {
        std::thread::spawn(surface).join().unwrap()
    } else {
        surface()
    };
    assert_eq!(runtime.tokio_handle().is_some(), !create_outside_runtime);
    let internal = context(&runtime).runtime_session_key(public);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let done_tx = Arc::new(Mutex::new(Some(done_tx)));
    let hook_thread = Arc::new(Mutex::new(None));
    let hook_thread_slot = hook_thread.clone();
    let expected = internal.clone();
    let _hook = crate::session::register_scoped_session_end_hook(move |ended| {
        if ended != expected {
            return;
        }
        *hook_thread_slot.lock().unwrap() = Some(std::thread::current().id());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                handle.spawn(async move {
                    let _ = tx.send(());
                });
            }
        }
    });

    let started = runtime
        .invoke("start_session", json!({"session": public}))
        .await
        .unwrap();
    assert_ne!(started.is_error, Some(true));
    assert!(runtime.tokio_handle().is_some());

    runtime.stop_maintenance();
    runtime.spawn_maintenance(
        Duration::from_millis(10),
        Duration::ZERO,
        RECORDING_IDLE_TTL,
    );
    let maintenance_thread_id = {
        let maintenance = runtime.maintenance.lock().unwrap();
        maintenance.as_ref().unwrap().thread.thread().id()
    };

    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("idle eviction from lifecycle maintenance must run spawned async cleanup")
        .expect("async cleanup task must complete");
    assert_eq!(
        *hook_thread.lock().unwrap(),
        Some(maintenance_thread_id),
        "eviction hook must run on the dedicated lifecycle maintenance thread"
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.shutdown())
        .await
        .expect("shutdown must not deadlock with lifecycle maintenance");
}

#[tokio::test]
async fn maintenance_runs_async_cleanup_on_current_thread_runtime() {
    assert_idle_eviction_runs_async_cleanup("idle-async-current-thread", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn maintenance_runs_async_cleanup_on_multi_thread_runtime() {
    assert_idle_eviction_runs_async_cleanup("idle-async-multi-thread", false).await;
}

#[tokio::test]
async fn maintenance_runs_async_cleanup_when_created_outside_runtime() {
    assert_idle_eviction_runs_async_cleanup("idle-async-created-outside", true).await;
}

#[tokio::test]
async fn a_process_surface_dispatches_in_the_process_scope_and_leaves_it_running() {
    let surface = DriverSurface::for_process(|| Ok::<_, ()>(registry())).unwrap();
    let public = "process-surface-session";
    let internal = process_context().unwrap().runtime_session_key(public);
    let started = surface
        .invoke("start_session", json!({"session": public}))
        .await
        .unwrap();
    assert_ne!(started.is_error, Some(true));
    assert!(session::has_session_activity(&internal));

    surface.shutdown().await;
    assert!(surface.invoke("list_sessions", json!({})).await.is_none());
    let registry = surface.registry().clone();
    drop(surface);
    assert!(session::has_session_activity(&internal));
    let ended = registry
        .invoke("end_session", json!({"session": public}))
        .await;
    assert_ne!(ended.is_error, Some(true));
}

#[tokio::test]
async fn runtime_cleanups_run_at_shutdown_and_again_at_the_last_drop() {
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let runtime = surface_with_registry(|| {
        let mut registry = registry();
        let held = Arc::clone(&held);
        registry.retain_runtime_cleanup(move || held.store(false, Ordering::Relaxed));
        registry
    });
    let retained_registry = Arc::clone(runtime.registry());

    assert!(held.load(Ordering::Relaxed));
    runtime.shutdown().await;
    assert!(!held.load(Ordering::Relaxed));

    // Input that outlived its cancelled call brings the resource back.
    held.store(true, Ordering::Relaxed);
    drop(runtime);
    assert!(held.load(Ordering::Relaxed));
    drop(retained_registry);
    assert!(!held.load(Ordering::Relaxed));
}
