// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::lifecycle::*;
use super::rollup::*;
use super::store::*;
use super::*;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::Instant;

use crate::env_vars::Overrides;

// Telemetry tests share process-wide statics (pending sends, session
// aggregates), so they still run one at a time. Environment changes are
// thread-local `Overrides`, never `std::env::set_var`.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_rollup_state(home: &Path) -> DailyRollupState {
    load_rollup_state(home).unwrap_or_default()
}

/// `record_rollup` for a given identity, clock and transport.
fn record_rollup_for_identity_with(
    home: &Path,
    identity: &InstallationIdentity,
    transport: Transport,
    now: u64,
    mutate: impl FnOnce(&mut RollupCounts),
    post: &mut impl FnMut(&Value) -> Result<u16, String>,
) -> bool {
    let Some((pending, payload)) = claim_summary(home, identity, transport, now, mutate) else {
        return false;
    };
    let delivered = post_success(post, &payload, event::DAILY_SUMMARY);
    if delivered {
        commit_rollup_flush(home, &pending, now);
    }
    delivered
}

const TEST_CHILD_KIND: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_KIND";
const TEST_CHILD_ROOT: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_ROOT";
const TEST_CHILD_INDEX: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_INDEX";
const TEST_CHILD_CANDIDATE: &str = "CUA_DRIVER_TELEMETRY_TEST_CHILD_CANDIDATE";

fn with_isolated_home<R>(test: impl FnOnce(&Path) -> R) -> R {
    let root = std::env::temp_dir().join(format!("cua-telemetry-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mut env = Overrides::new();
    env.set(ENV_TELEMETRY_HOME, root.join(HOME_SUBDIRECTORY))
        .unset(ENV_TELEMETRY_ENABLED)
        .unset(ENV_TELEMETRY_ENABLED_COMPAT)
        .unset("DO_NOT_TRACK")
        .unset("CUA_TELEMETRY")
        .unset("CUA_HOME");
    for name in CI_VARIABLES {
        env.unset(name);
    }
    let result = test(&root);
    drop(env);
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn wait_for_path(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

fn wait_for_children_ready(directory: &Path, count: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let ready = std::fs::read_dir(directory)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("ready-"))
            .count();
        if ready == count {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("poll test child") {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.try_wait().expect("poll test child")
}

fn spawn_test_child(kind: &str, root: &Path, index: usize) -> Child {
    let mut command = Command::new(std::env::current_exe().expect("current test executable"));
    Overrides::apply(&mut command);
    command
        .arg(match kind {
            "identity" => "telemetry::tests::identity_process_child",
            "lifecycle-winner" | "lifecycle-contender" => {
                "telemetry::tests::lifecycle_process_child"
            }
            _ => panic!("unknown test child kind"),
        })
        .arg("--exact")
        .arg("--nocapture")
        .env(TEST_CHILD_KIND, kind)
        .env(TEST_CHILD_ROOT, root)
        .env(TEST_CHILD_INDEX, index.to_string())
        .env(TEST_CHILD_CANDIDATE, uuid::Uuid::new_v4().to_string())
        .spawn()
        .expect("spawn telemetry test child")
}

#[test]
fn identity_process_child() {
    if std::env::var(TEST_CHILD_KIND).ok().as_deref() != Some("identity") {
        return;
    }
    let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("test child root"));
    let index = std::env::var(TEST_CHILD_INDEX).expect("test child index");
    let candidate = std::env::var(TEST_CHILD_CANDIDATE).expect("test child candidate");
    std::fs::write(root.join(format!("ready-{index}")), "1").expect("signal ready");
    assert!(wait_for_path(&root.join("go"), Duration::from_secs(15)));
    let path = marker_path(TELEMETRY_ID_FILE_NAME).expect("identity path");
    let id = persist_install_id_if_absent(&path, &candidate).expect("persist identity");
    std::fs::write(root.join(format!("result-{index}")), id).expect("write result");
}

#[test]
fn lifecycle_process_child() {
    let Ok(kind) = std::env::var(TEST_CHILD_KIND) else {
        return;
    };
    if !matches!(kind.as_str(), "lifecycle-winner" | "lifecycle-contender") {
        return;
    }
    let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("test child root"));
    let index = std::env::var(TEST_CHILD_INDEX).expect("test child index");
    let mut call = 0usize;
    capture_install_with_poster(false, |payload| {
        call += 1;
        std::fs::write(
            root.join(format!("event-{index}-{call}.json")),
            serde_json::to_vec(payload).expect("serialize captured event"),
        )
        .expect("write captured event");
        if kind == "lifecycle-winner" && call == 1 {
            std::fs::write(root.join("winner-ready"), "1").expect("signal winner ready");
            if !wait_for_path(&root.join("release-winner"), Duration::from_secs(15)) {
                return Err("parent did not release lifecycle winner".to_owned());
            }
        }
        Ok(200)
    });
    std::fs::write(
        root.join(format!("observed-id-{index}")),
        read_install_id().unwrap_or_default(),
    )
    .expect("write observed identity");
}

#[test]
fn installation_identity_creation_is_atomic_across_processes() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        const CHILDREN: usize = 8;
        let mut children: Vec<_> = (0..CHILDREN)
            .map(|index| spawn_test_child("identity", root, index))
            .collect();
        assert!(wait_for_children_ready(
            root,
            CHILDREN,
            Duration::from_secs(15)
        ));
        std::fs::write(root.join("go"), "1").unwrap();
        for child in &mut children {
            let status = wait_for_child(child, Duration::from_secs(15));
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            assert!(
                status.is_some_and(|status| status.success()),
                "identity child must finish successfully"
            );
        }

        let persisted = read_install_id().expect("persisted identity");
        assert!(uuid::Uuid::parse_str(&persisted).is_ok());
        for index in 0..CHILDREN {
            let observed = std::fs::read_to_string(root.join(format!("result-{index}")))
                .expect("child result");
            assert_eq!(observed, persisted);
        }
    });
}

#[test]
fn lifecycle_registration_is_single_writer_and_non_blocking_across_processes() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let mut winner = spawn_test_child("lifecycle-winner", root, 0);
        assert!(wait_for_path(
            &root.join("winner-ready"),
            Duration::from_secs(15)
        ));

        let mut contender = spawn_test_child("lifecycle-contender", root, 1);
        let contender_status = wait_for_child(&mut contender, Duration::from_secs(5));
        if contender_status.is_none() {
            let _ = std::fs::write(root.join("release-winner"), "1");
            let _ = contender.kill();
            let _ = winner.kill();
        }
        assert!(
            contender_status.is_some_and(|status| status.success()),
            "contender must skip a busy lifecycle lock without waiting for network delivery"
        );

        std::fs::write(root.join("release-winner"), "1").unwrap();
        let winner_status = wait_for_child(&mut winner, Duration::from_secs(15));
        if winner_status.is_none() {
            let _ = winner.kill();
            let _ = winner.wait();
        }
        assert!(
            winner_status.is_some_and(|status| status.success()),
            "lifecycle winner must finish successfully"
        );

        let mut events = std::fs::read_dir(root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("event-"))
            .map(|entry| {
                serde_json::from_slice::<Value>(&std::fs::read(entry.path()).unwrap()).unwrap()
            })
            .collect::<Vec<_>>();
        events.sort_by_key(|event| event["event"].as_str().unwrap_or_default().to_owned());
        assert_eq!(events.len(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|item| item["event"] == event::INSTALLATION_REGISTERED)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|item| item["event"] == event::RELEASE_INSTALLED)
                .count(),
            1
        );
        let persisted = read_install_id().expect("persisted identity");
        assert!(events.iter().all(|item| item["distinct_id"] == persisted));
        for index in 0..=1 {
            assert_eq!(
                std::fs::read_to_string(root.join(format!("observed-id-{index}"))).unwrap(),
                persisted
            );
        }
        assert!(root
            .join(HOME_SUBDIRECTORY)
            .join(INSTALLATION_RECORDED_FILE_NAME)
            .exists());
        assert!(release_marker_path(current_product_version())
            .unwrap()
            .exists());
    });
}

#[test]
fn precedence_is_environment_then_persisted_then_default() {
    let _guard = env_lock();
    with_isolated_home(|_| {
        assert_eq!(effective_enabled(), (true, "default"));
        set_enabled(false).unwrap();
        assert_eq!(effective_enabled(), (false, "persisted"));
        let mut env = Overrides::new();
        env.set(ENV_TELEMETRY_ENABLED, "true");
        assert_eq!(effective_enabled(), (true, "environment"));
    });
}

#[test]
fn shared_cua_switches_turn_the_driver_off() {
    let _guard = env_lock();
    with_isolated_home(|home| {
        assert_eq!(effective_enabled(), (true, "default"));
        let mut env = Overrides::new();
        env.set("DO_NOT_TRACK", "1")
            .set(ENV_TELEMETRY_ENABLED, "true");
        assert_eq!(effective_enabled(), (false, "do_not_track"));
        env.unset("DO_NOT_TRACK")
            .unset(ENV_TELEMETRY_ENABLED)
            .set("CUA_TELEMETRY", "0");
        assert_eq!(effective_enabled(), (false, "environment_shared"));
        env.unset("CUA_TELEMETRY");
        let cua_home = home.join("cua-home");
        std::fs::create_dir_all(&cua_home).unwrap();
        std::fs::write(
            cua_home.join("config.toml"),
            "[telemetry]\nenabled = \"off\"\n",
        )
        .unwrap();
        env.set("CUA_HOME", &cua_home);
        assert_eq!(effective_enabled(), (false, "shared_config"));
        // The driver's own switch still wins over the shared file.
        env.set(ENV_TELEMETRY_ENABLED, "true");
        assert_eq!(effective_enabled(), (true, "environment"));
    });
}

#[test]
fn persisted_install_channel_prevents_first_run_attribution_race() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME),
            "install_script",
        )
        .unwrap();
        assert_eq!(install_channel(), "install_script");

        let mut env = Overrides::new();
        env.set(ENV_INSTALL_CHANNEL, "update_apply");
        assert_eq!(install_channel(), "update_apply");
        env.unset(ENV_INSTALL_CHANNEL);

        std::fs::write(home.join(TELEMETRY_INSTALL_CHANNEL_FILE_NAME), "invalid").unwrap();
        assert_eq!(install_channel(), "first_run");
    });
}

#[test]
fn disabled_install_makes_no_request_or_marker_and_keeps_existing_id() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::write(home.join(TELEMETRY_ID_FILE_NAME), &id).unwrap();
        set_enabled(false).unwrap();
        let mut env = Overrides::new();
        env.set(ENV_TELEMETRY_ENABLED, "false");
        let mut calls = 0;
        capture_install_with_poster(false, |_| {
            calls += 1;
            Ok(200)
        });
        assert_eq!(calls, 0);
        assert_eq!(read_install_id().as_deref(), Some(id.as_str()));
        assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
        assert!(!home.join(TELEMETRY_RETRY_AFTER_FILE_NAME).exists());
    });
}

#[test]
fn disabled_permissions_events_do_not_create_an_installation_id() {
    let _guard = env_lock();
    with_isolated_home(|_| {
        set_enabled(false).unwrap();
        capture_permissions_gate_started(true, false);
        capture_permissions_gate_dismissed(true, false, Duration::from_secs(3));
        capture_permissions_gate_completed(
            true,
            false,
            true,
            true,
            "dismissed_then_granted",
            Duration::from_secs(3),
        );
        assert!(read_install_id().is_none());
    });
}

#[test]
fn permissions_resolution_covers_grant_dismissal_recovery_and_timeout() {
    assert_eq!(permissions_gate_resolution(false, false), "granted");
    assert_eq!(
        permissions_gate_resolution(false, true),
        "dismissed_then_granted"
    );
    assert_eq!(permissions_gate_resolution(true, false), "timeout");
    assert_eq!(permissions_gate_resolution(true, true), "timeout");
}

/// A process forked by a parallel test holds a copy of the lifecycle lock
/// descriptor until it execs, which makes the non-blocking lock report
/// busy. Retry until the poster runs so that window cannot fail the test.
fn capture_install_until_posted(mut post: impl FnMut(&Value) -> Result<u16, String>) {
    for _ in 0..200 {
        let mut posted = false;
        capture_install_with_poster(false, |payload| {
            posted = true;
            post(payload)
        });
        if posted {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("lifecycle lock stayed busy");
}

#[test]
fn lifecycle_markers_are_written_only_after_each_2xx() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        let mut calls = 0;
        capture_install_until_posted(|_| {
            calls += 1;
            if calls == 1 {
                Ok(200)
            } else {
                Ok(500)
            }
        });
        assert!(home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
        assert!(!release_marker_path(current_product_version())
            .unwrap()
            .exists());

        remove_file_if_exists(&home.join(TELEMETRY_RETRY_AFTER_FILE_NAME)).unwrap();
        capture_install_until_posted(|_| Ok(200));
        assert!(release_marker_path(current_product_version())
            .unwrap()
            .exists());
    });
}

#[test]
fn failed_lifecycle_delivery_defers_retries_without_marking_success() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        let mut calls = 0;
        capture_install_until_posted(|_| {
            calls += 1;
            Ok(503)
        });
        assert_eq!(calls, 1);
        assert!(lifecycle_retry_deferred());
        assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());

        capture_install_with_poster(false, |_| {
            calls += 1;
            Ok(200)
        });
        assert_eq!(
            calls, 1,
            "retry backoff must prevent per-command network stalls"
        );
    });
}

#[test]
fn reset_erases_identity_and_markers_but_preserves_preference() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        set_enabled(false).unwrap();
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::write(
            home.join(TELEMETRY_ID_FILE_NAME),
            uuid::Uuid::new_v4().to_string(),
        )
        .unwrap();
        write_marker(&home.join(INSTALLATION_RECORDED_FILE_NAME)).unwrap();
        write_marker(&release_marker_path("1.2.3").unwrap()).unwrap();
        write_rollup_state(&home, &DailyRollupState::default()).unwrap();
        reset_id().unwrap();
        assert_eq!(persisted_enabled(), Some(false));
        assert!(read_install_id().is_none());
        assert!(!home.join(INSTALLATION_RECORDED_FILE_NAME).exists());
        assert!(!home.join(ROLLUP_FILE_NAME).exists());
        assert!(home.join(TELEMETRY_IDENTITY_LOCK_FILE_NAME).exists());
        assert!(home.join(ROLLUP_LOCK_FILE_NAME).exists());
    });
}

#[test]
fn reset_erases_legacy_identity_before_migration_can_restore_it() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("cua-telemetry-reset-{}", uuid::Uuid::new_v4()));
    let current = root.join(HOME_SUBDIRECTORY);
    let legacy = root.join(LEGACY_HOME_SUBDIRECTORY);
    std::fs::create_dir_all(&legacy).unwrap();
    let legacy_id = uuid::Uuid::new_v4().to_string();
    std::fs::write(legacy.join(TELEMETRY_ID_FILE_NAME), &legacy_id).unwrap();
    std::fs::write(legacy.join(INSTALLATION_RECORDED_FILE_NAME), "1").unwrap();

    reset_id_in_homes(&current, Some(&legacy)).unwrap();
    assert!(!current.join(TELEMETRY_ID_FILE_NAME).exists());
    assert!(!legacy.join(TELEMETRY_ID_FILE_NAME).exists());
    assert!(!legacy.join(INSTALLATION_RECORDED_FILE_NAME).exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v3_payload_disables_geoip_and_sends_no_ip_or_client_timestamp() {
    let _guard = env_lock();
    let identity = InstallationIdentity {
        id: "test-id".into(),
        persisted: true,
    };
    let payload = build_payload(
        event::MCP_TOOL_COMPLETED,
        &json!({"tool_name": "click", "success": true}),
        &identity,
        Transport::McpStdio,
    );
    assert!(payload.get("timestamp").is_none());
    let properties = payload["properties"].as_object().unwrap();
    for required in [
        "telemetry_schema_version",
        "product_version",
        "os_family",
        "os_major",
        "arch",
        "is_ci",
        "is_synthetic",
        "transport",
        "process_session_id",
        "id_persisted",
        "$process_person_profile",
        "$lib",
        "$lib_version",
        "tool_name",
        "success",
    ] {
        assert!(properties.contains_key(required), "missing {required}");
    }
    assert_eq!(properties["telemetry_schema_version"], 3);
    assert_eq!(properties["is_synthetic"], false);
    assert_eq!(properties["$geoip_disable"], true);
    assert!(!properties.contains_key("$ip"));
    let serialized = serde_json::to_string(&payload)
        .unwrap()
        .to_ascii_lowercase();
    for forbidden in [
        "prompt",
        "task_text",
        "arguments",
        "result_text",
        "typed_text",
        "clipboard",
        "screenshot",
        "accessibility_tree",
        "window_title",
        "application_name",
        "file_path",
        "url",
        "raw_error",
        "stack_trace",
        "initialize_payload",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "payload contains {forbidden}: {serialized}"
        );
    }
}

#[test]
fn synthetic_marker_is_explicit_and_common_to_all_events() {
    let _guard = env_lock();
    let mut env = Overrides::new();
    env.set(ENV_TELEMETRY_SYNTHETIC, "true");
    let payload = inspect_event(event::MCP_TOOL_COMPLETED).unwrap();
    assert_eq!(payload["properties"]["is_synthetic"], true);
}

#[test]
fn execution_mode_requires_the_exact_embedded_sentinel() {
    let _guard = env_lock();
    let name = cua_driver_core::EMBEDDED_ENV;
    let mut env = Overrides::new();
    env.unset(name);
    assert_eq!(execution_mode(), "standalone");
    env.set(name, "1");
    assert_eq!(execution_mode(), "embedded");
    env.set(name, "true");
    assert_eq!(execution_mode(), "standalone");
}

#[test]
fn disabled_agent_session_observation_creates_no_state_or_identity() {
    use cua_driver_core::server::{
        DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation, ToolErrorClass,
        ToolOperation, ToolRefusalCode,
    };
    use cua_driver_core::session::{
        SessionDeclaration, SessionObserver, SessionStartObservation, SessionTransport,
    };

    let _guard = env_lock();
    with_isolated_home(|_| {
        set_enabled(false).unwrap();
        let session_id = "private-disabled-session-telemetry-test";
        TelemetryObserver.on_session_started(
            session_id,
            SessionStartObservation {
                declaration: SessionDeclaration::StartSession,
                revived: false,
                transport: SessionTransport::McpStdio,
                client_kind: cua_driver_core::session::SessionClientKind::Mcp,
            },
        );
        capture_tool_completed(
            ToolCompletionObservation {
                tool_name: "browser_prepare".into(),
                operation: ToolOperation::BrowserPrepareExistingProfile,
                computer_action: false,
                success: true,
                error_class: ToolErrorClass::None,
                refusal_code: ToolRefusalCode::BrowserConsentRevoked,
                duration_bucket: DurationBucket::Ms50To249,
                output_type: OutputType::Text,
                output_size_bucket: OutputSizeBucket::Under1KiB,
            },
            Transport::McpStdio,
        );
        assert!(!AGENT_SESSIONS.lock().unwrap().contains_key(session_id));
        assert!(read_install_id().is_none());
    });
}

#[test]
fn ci_environment_disables_telemetry_unless_explicitly_overridden() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        assert_eq!(effective_enabled(), (true, "default"));

        for var in ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "BUILDKITE", "CI_NAME"] {
            let mut env = Overrides::new();
            env.set(var, "true");
            assert_eq!(effective_enabled(), (false, "ci"), "var={var}");
        }

        for falsy in ["", " ", "0", "false", "FALSE"] {
            let mut env = Overrides::new();
            env.set("CI", falsy);
            assert_eq!(effective_enabled(), (true, "default"), "falsy={falsy:?}");
        }

        let mut env = Overrides::new();
        env.set("CI", "1");
        set_enabled(true).unwrap();
        assert_eq!(effective_enabled(), (false, "ci"));
        set_enabled(false).unwrap();
        assert_eq!(effective_enabled(), (false, "persisted"));

        env.set(ENV_TELEMETRY_ENABLED, "1");
        assert_eq!(effective_enabled(), (true, "environment"));
        env.unset(ENV_TELEMETRY_ENABLED).set("CUA_TELEMETRY", "1");
        assert_eq!(effective_enabled(), (true, "environment_shared"));
        env.set("DO_NOT_TRACK", "1");
        assert_eq!(effective_enabled(), (false, "do_not_track"));

        env.unset("DO_NOT_TRACK").unset("CUA_TELEMETRY");
        let mut posts = 0usize;
        capture_install_with_poster(false, |_| {
            posts += 1;
            Ok(200)
        });
        record_cli_completed("call", 0);
        assert_eq!(posts, 0);
        assert!(read_install_id().is_none());
        assert!(!home.join(ROLLUP_FILE_NAME).exists());
    });
}

#[test]
fn high_frequency_events_accumulate_locally_without_per_call_sends() {
    use cua_driver_core::protocol::InitializeMetadata;
    use cua_driver_core::server::{
        DurationBucket, OutputSizeBucket, OutputType, ToolCompletionObservation, ToolErrorClass,
        ToolOperation, ToolRefusalCode,
    };
    use cua_driver_core::session::{
        CaptureModality, SessionClientKind, SessionDeclaration, SessionEndReason, SessionObserver,
        SessionStartObservation, SessionTransport,
    };

    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        MCP_SESSION_OBSERVED.lock().unwrap().clear();

        record_cli_completed("call", 0);
        record_cli_completed("status", 1);
        record_cli_completed("private-secret-command", 0);
        capture_serve_start();
        capture_mcp_startup_completed(true);
        capture_mcp_startup_completed(false);
        capture_mcp_session_started(
            InitializeMetadata {
                client_name: Some("Claude Desktop".into()),
                client_version: Some("1.2.3".into()),
                protocol_version: Some("2025-11-25".into()),
                ..Default::default()
            },
            Transport::McpStdio,
        );
        let click = ToolCompletionObservation {
            tool_name: "click".into(),
            operation: ToolOperation::NotApplicable,
            computer_action: true,
            success: true,
            error_class: ToolErrorClass::None,
            refusal_code: ToolRefusalCode::None,
            duration_bucket: DurationBucket::Under10Ms,
            output_type: OutputType::Text,
            output_size_bucket: OutputSizeBucket::Under1KiB,
        };
        capture_tool_completed(click.clone(), Transport::McpStdio);
        capture_tool_completed(
            ToolCompletionObservation {
                tool_name: "private/secret/tool".into(),
                operation: ToolOperation::NotApplicable,
                computer_action: false,
                success: false,
                error_class: ToolErrorClass::UnknownTool,
                refusal_code: ToolRefusalCode::None,
                duration_bucket: DurationBucket::Under10Ms,
                output_type: OutputType::Empty,
                output_size_bucket: OutputSizeBucket::Empty,
            },
            Transport::McpHttp,
        );
        TelemetryObserver.on_session_started(
            "rollup-test-session",
            SessionStartObservation {
                declaration: SessionDeclaration::StartSession,
                revived: false,
                transport: SessionTransport::McpStdio,
                client_kind: SessionClientKind::Mcp,
            },
        );
        TelemetryObserver.on_tool_completed(
            "rollup-test-session",
            SessionTransport::McpStdio,
            true,
            Some(CaptureModality::Window),
            &click,
        );
        TelemetryObserver.on_session_ended("rollup-test-session", SessionEndReason::Explicit, None);
        TelemetryObserver.on_session_started(
            "rollup-test-implicit",
            SessionStartObservation {
                declaration: SessionDeclaration::ImplicitFirstAction,
                revived: false,
                transport: SessionTransport::Daemon,
                client_kind: SessionClientKind::Cli,
            },
        );
        TelemetryObserver.on_session_ended(
            "rollup-test-implicit",
            SessionEndReason::ProcessExit,
            None,
        );
        capture_update_checked(UpdateCheckOutcome::Available);
        capture_update_checked(UpdateCheckOutcome::Unavailable);

        assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
        let raw = std::fs::read_to_string(home.join(ROLLUP_FILE_NAME)).unwrap();
        assert!(!raw.contains("private-secret-command"));
        assert!(!raw.contains("private/secret/tool"));

        let state: DailyRollupState = serde_json::from_str(&raw).unwrap();
        assert!(state.last_flush_epoch_secs.is_none());
        assert_eq!(state.budget_events_sent, 0);
        assert_eq!(state.counts.cli_commands_total, 3);
        assert_eq!(state.counts.cli_errors_total, 1);
        assert_eq!(state.counts.cli_commands.get("call"), Some(&1));
        assert_eq!(state.counts.cli_commands.get("status"), Some(&1));
        assert_eq!(state.counts.cli_commands.get("other"), Some(&1));
        assert_eq!(state.counts.serve_starts, 1);
        assert_eq!(state.counts.mcp_startups_total, 2);
        assert_eq!(state.counts.mcp_startup_errors, 1);
        assert_eq!(state.counts.mcp_sessions_started, 1);
        assert_eq!(state.counts.mcp_clients.get("claude_code"), Some(&1));
        assert_eq!(state.counts.tool_calls_total, 2);
        assert_eq!(state.counts.tool_errors_total, 1);
        assert_eq!(state.counts.computer_actions_total, 1);
        assert_eq!(state.counts.tool_calls.get("click"), Some(&1));
        assert_eq!(state.counts.tool_calls.get("other"), Some(&1));
        assert_eq!(state.counts.sessions_started, 2);
        assert_eq!(state.counts.sessions_ended, 2);
        assert_eq!(state.counts.sessions_explicit, 1);
        assert_eq!(state.counts.sessions_implicit, 1);
        assert_eq!(state.counts.modalities.get("window"), Some(&1));
        assert_eq!(state.counts.update_checks_total, 2);
        assert_eq!(state.counts.update_checks_available, 1);
        assert_eq!(state.counts.update_checks_unavailable, 1);

        let has_temp_files = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains(".tmp-"));
        assert!(!has_temp_files);
    });
}

#[test]
fn daily_rollup_flushes_at_most_once_per_24_hours_and_resets_counters() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let identity = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: true,
        };
        let t0 = 1_700_000_000u64;
        let sent = std::cell::RefCell::new(Vec::new());
        let mut post = |payload: &Value| {
            sent.borrow_mut().push(payload.clone());
            Ok(200)
        };

        for _ in 0..5 {
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
        }
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS - 1,
            |counts| counts.cli_commands_total += 1,
            &mut post,
        ));
        assert!(sent.borrow().is_empty());

        // Crossing the 24-hour boundary flushes exactly one summary.
        assert!(record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS,
            |counts| counts.cli_commands_total += 1,
            &mut post,
        ));
        assert_eq!(sent.borrow().len(), 1);
        {
            let sent_ref = sent.borrow();
            let payload = &sent_ref[0];
            assert_eq!(payload["event"], event::DAILY_SUMMARY);
            assert!(payload.get("timestamp").is_none());
            assert_eq!(payload["properties"]["cli_commands_total"], 7);
            assert_eq!(
                payload["properties"]["window_duration_secs"],
                DAILY_ROLLUP_INTERVAL_SECS
            );
            assert_eq!(payload["properties"]["$process_person_profile"], false);
            assert_eq!(payload["properties"]["$geoip_disable"], true);
            assert_eq!(payload["properties"]["id_persisted"], true);
        }

        // Subsequent calls within the next 24 hours do not flush.
        for _ in 0..3 {
            assert!(!record_rollup_for_identity_with(
                &home,
                &identity,
                Transport::Cli,
                t0 + DAILY_ROLLUP_INTERVAL_SECS + 1,
                |counts| counts.cli_commands_total += 1,
                &mut post,
            ));
        }
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + 2 * DAILY_ROLLUP_INTERVAL_SECS,
            |counts| counts.cli_commands_total += 1,
            &mut post,
        ));
        assert_eq!(sent.borrow().len(), 1);

        // Second window began at t0 + 24h + 1s, so it flushes at t0 + 48h + 1s.
        assert!(record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + 2 * DAILY_ROLLUP_INTERVAL_SECS + 1,
            |counts| counts.cli_commands_total += 1,
            &mut post,
        ));
        assert_eq!(sent.borrow().len(), 2);
        assert_eq!(sent.borrow()[1]["properties"]["cli_commands_total"], 5);
    });
}

#[test]
fn failed_daily_rollup_flush_restores_counts_and_backs_off() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let identity = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: true,
        };
        let t0 = 1_700_000_000u64;
        let mut fail_post = |_: &Value| Ok(503);

        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0,
            |counts| counts.cli_commands_total += 2,
            &mut fail_post,
        ));
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS,
            |counts| counts.cli_commands_total += 3,
            &mut fail_post,
        ));

        let ok_payloads = std::cell::RefCell::new(Vec::new());
        let mut ok_post = |payload: &Value| {
            ok_payloads.borrow_mut().push(payload.clone());
            Ok(200)
        };
        // Inside retry backoff window: accumulate without attempting HTTP.
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS + 10,
            |counts| counts.cli_commands_total += 4,
            &mut ok_post,
        ));
        assert_eq!(ok_payloads.borrow().len(), 0);

        // Once backoff expires, the restored + new counts flush together.
        assert!(record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS + DAILY_FLUSH_RETRY_BACKOFF_SECS,
            |counts| counts.cli_commands_total += 1,
            &mut ok_post,
        ));
        assert_eq!(ok_payloads.borrow().len(), 1);
        assert_eq!(
            ok_payloads.borrow()[0]["properties"]["cli_commands_total"],
            10
        );
        let persisted = read_rollup_state(&home);
        assert!(persisted.counts.is_empty());
        assert_eq!(persisted.budget_events_sent, 2);
    });
}

#[test]
fn persistent_daily_cap_limits_all_events_per_install() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let identity = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: true,
        };
        let t0 = 1_700_000_000u64;
        let mut emitted = 0u32;

        // 2 lifecycle events count against the shared cap.
        capture_install_for_identity_locked(&home, &identity, t0, &mut |_| {
            emitted += 1;
            Ok(200)
        });
        assert_eq!(emitted, 2);

        // Attempt 20 more bounded events; only 8 more fit under the cap of 10.
        for _ in 0..20 {
            let sent = capture_bounded_with(
                &home,
                &identity,
                event::UPDATE_APPLY_STARTED,
                json!({}),
                Transport::Cli,
                t0 + 60,
                |_, _| emitted += 1,
            );
            if emitted < DAILY_EVENT_CAP_PER_INSTALL {
                assert!(sent);
            }
        }
        assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL);
        assert_eq!(
            read_rollup_state(&home).budget_events_sent,
            DAILY_EVENT_CAP_PER_INSTALL
        );

        // Even a due rollup flush is blocked while the daily cap is exhausted.
        let mut state = read_rollup_state(&home);
        state.window_started_epoch_secs = Some(t0 - DAILY_ROLLUP_INTERVAL_SECS);
        state.counts.cli_commands_total = 42;
        write_rollup_state(&home, &state).unwrap();
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + 120,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                emitted += 1;
                Ok(200)
            },
        ));
        assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL);

        // After 24 hours the budget window rotates and allows sends again.
        assert!(record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                emitted += 1;
                Ok(200)
            },
        ));
        assert_eq!(emitted, DAILY_EVENT_CAP_PER_INSTALL + 1);
        assert_eq!(read_rollup_state(&home).budget_events_sent, 1);
    });
}

#[test]
fn ephemeral_and_read_only_installs_never_emit_telemetry() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let ephemeral = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: false,
        };
        let t0 = 1_700_000_000u64;
        let mut emitted = 0usize;

        capture_install_for_identity_locked(&home, &ephemeral, t0, &mut |_| {
            emitted += 1;
            Ok(200)
        });
        assert!(!capture_bounded_with(
            &home,
            &ephemeral,
            event::UPDATE_APPLY_STARTED,
            json!({}),
            Transport::Cli,
            t0,
            |_, _| emitted += 1,
        ));
        assert!(!record_rollup_for_identity_with(
            &home,
            &ephemeral,
            Transport::Cli,
            t0 + DAILY_ROLLUP_INTERVAL_SECS,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                emitted += 1;
                Ok(200)
            },
        ));
        assert_eq!(emitted, 0);

        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            // Simulate a read-only image with a pre-baked ID and no lifecycle markers.
            let id = uuid::Uuid::new_v4().to_string();
            std::fs::write(home.join(TELEMETRY_ID_FILE_NAME), &id).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();

            capture_install_with_poster(false, |_| {
                emitted += 1;
                Ok(200)
            });
            let persisted_id = InstallationIdentity {
                id,
                persisted: true,
            };
            assert!(!capture_bounded_with(
                &home,
                &persisted_id,
                event::UPDATE_APPLY_STARTED,
                json!({}),
                Transport::Cli,
                t0,
                |_, _| emitted += 1,
            ));
            assert!(!record_rollup_for_identity_with(
                &home,
                &persisted_id,
                Transport::Cli,
                t0,
                |counts| counts.cli_commands_total += 1,
                &mut |_| {
                    emitted += 1;
                    Ok(200)
                },
            ));
            let exe = std::env::current_exe().unwrap();
            assert!(spawn_first_run_registration_worker_with_args(
                &exe,
                std::iter::empty::<&std::ffi::OsStr>(),
            )
            .is_none());

            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(emitted, 0);
        }
    });
}

#[test]
fn rollup_map_keys_are_bounded_and_corrupt_file_recovers() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let mut map = Counters::new();
        for index in 0..(MAX_ROLLUP_MAP_KEYS + 20) {
            increment_bounded_map(&mut map, &format!("tool_{index}"), 1);
        }
        assert_eq!(map.len(), MAX_ROLLUP_MAP_KEYS);
        assert_eq!(map.values().sum::<u64>(), (MAX_ROLLUP_MAP_KEYS + 20) as u64);
        assert_eq!(map.get("other"), Some(&21));

        // Even if a caller supplies MAX_ROLLUP_MAP_KEYS keys without "other",
        // incrementing another key folds overflow into "other" within the cap.
        let mut full_without_other = Counters::new();
        for index in 0..MAX_ROLLUP_MAP_KEYS {
            full_without_other.insert(format!("k_{index:03}"), 1);
        }
        increment_bounded_map(&mut full_without_other, "extra", 5);
        assert_eq!(full_without_other.len(), MAX_ROLLUP_MAP_KEYS);
        assert_eq!(full_without_other.get("other"), Some(&6));
        assert_eq!(
            full_without_other.values().sum::<u64>(),
            (MAX_ROLLUP_MAP_KEYS + 5) as u64
        );

        // Deserializing an oversized map on disk clamps to MAX_ROLLUP_MAP_KEYS
        // and drops zero-valued entries while preserving the total count.
        let mut raw_state = DailyRollupState::default();
        for index in 0..(MAX_ROLLUP_MAP_KEYS + 40) {
            raw_state
                .counts
                .tool_calls
                .insert(format!("t{index:03}"), 2);
        }
        raw_state.counts.tool_calls.insert("zero_tool".into(), 0);
        std::fs::write(
            home.join(ROLLUP_FILE_NAME),
            serde_json::to_vec(&raw_state).unwrap(),
        )
        .unwrap();
        let loaded = read_rollup_state(&home);
        assert_eq!(loaded.counts.tool_calls.len(), MAX_ROLLUP_MAP_KEYS);
        assert!(loaded.counts.tool_calls.contains_key("other"));
        assert!(!loaded.counts.tool_calls.contains_key("zero_tool"));
        assert_eq!(
            loaded.counts.tool_calls.values().sum::<u64>(),
            ((MAX_ROLLUP_MAP_KEYS + 40) * 2) as u64
        );

        // Oversized files exceeding MAX_ROLLUP_FILE_BYTES fail closed.
        let mut oversized = vec![b' '; (MAX_ROLLUP_FILE_BYTES as usize) + 16];
        oversized[0] = b'{';
        oversized[1] = b'}';
        std::fs::write(home.join(ROLLUP_FILE_NAME), &oversized).unwrap();
        assert!(load_rollup_state(&home).is_err());
        assert_eq!(read_rollup_state(&home), DailyRollupState::default());

        std::fs::write(home.join(ROLLUP_FILE_NAME), "{not-valid-json").unwrap();
        assert!(
            update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
                counts.cli_commands_total += 1;
            })
            .is_none()
        );
        assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 1);
    });
}

#[test]
fn all_inspectable_events_disable_person_profiles_and_geoip() {
    let _guard = env_lock();
    assert!(INSPECTABLE_EVENTS.contains(&event::DAILY_SUMMARY));
    for event_name in INSPECTABLE_EVENTS {
        assert_ne!(*event_name, "$identify");
        let payload = inspect_event(event_name).unwrap();
        assert!(payload.get("timestamp").is_none(), "event={event_name}");
        let properties = payload["properties"].as_object().unwrap();
        assert_eq!(
            properties.get("$process_person_profile"),
            Some(&Value::Bool(false)),
            "event={event_name}"
        );
        assert_eq!(
            properties.get("$geoip_disable"),
            Some(&Value::Bool(true)),
            "event={event_name}"
        );
        for forbidden in ["$identify", "$set", "$set_once", "$ip"] {
            assert!(
                !properties.contains_key(forbidden),
                "event={event_name} contains {forbidden}"
            );
        }
    }
}

#[test]
fn concurrent_rollup_updates_preserve_every_increment() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = Arc::new(root.join(HOME_SUBDIRECTORY));
        std::fs::create_dir_all(home.as_ref()).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let home = Arc::clone(&home);
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        let deadline = Instant::now() + Duration::from_secs(10);
                        let mut applied = false;
                        while !applied {
                            assert!(
                                Instant::now() < deadline,
                                "timed out waiting to apply concurrent rollup increment"
                            );
                            assert!(update_rollup_and_claim_flush(
                                home.as_ref(),
                                1_700_000_000,
                                |counts| {
                                    counts.cli_commands_total += 1;
                                    applied = true;
                                },
                            )
                            .is_none());
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            read_rollup_state(home.as_ref()).counts.cli_commands_total,
            80
        );
    });
}

#[test]
fn rollup_update_skips_promptly_when_lock_is_held() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_home = home.clone();
        let holder = std::thread::spawn(move || {
            let lock = open_lock_file(&lock_home, ROLLUP_LOCK_FILE_NAME).unwrap();
            lock.lock().unwrap();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let started = Instant::now();
        let mut mutated = false;
        let pending = update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
            mutated = true;
            counts.cli_commands_total += 1;
        });
        let elapsed = started.elapsed();

        let _ = release_tx.send(());
        holder.join().unwrap();

        assert!(pending.is_none());
        assert!(!mutated);
        assert!(
            elapsed < Duration::from_secs(1),
            "expected bounded non-blocking lock attempt, took {elapsed:?}"
        );
        assert!(!home.join(ROLLUP_FILE_NAME).exists());

        // Once the lock is released, subsequent updates succeed normally.
        assert!(
            update_rollup_and_claim_flush(&home, 1_700_000_000, |counts| {
                counts.cli_commands_total += 1;
            })
            .is_none()
        );
        assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 1);
    });
}

#[test]
fn rollup_counts_persist_until_confirmed_2xx_and_preserve_in_flight_increments() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        std::fs::create_dir_all(&home).unwrap();
        let identity = InstallationIdentity {
            id: uuid::Uuid::new_v4().to_string(),
            persisted: true,
        };
        let t0 = 1_700_000_000u64;
        let t1 = t0 + DAILY_ROLLUP_INTERVAL_SECS;

        assert!(update_rollup_and_claim_flush(&home, t0, |counts| {
            counts.cli_commands_total += 3;
            increment_bounded_map(&mut counts.cli_commands, "call", 3);
            counts.tool_calls_total += 2;
            increment_bounded_map(&mut counts.tool_calls, "click", 2);
        })
        .is_none());

        // Claim a flush and simulate process exit/timeout before any HTTP response.
        let aborted = update_rollup_and_claim_flush(&home, t1, |counts| {
            counts.cli_commands_total += 2;
            increment_bounded_map(&mut counts.cli_commands, "call", 2);
        })
        .expect("flush must be claimed after 24h");
        assert_eq!(aborted.counts.cli_commands_total, 5);
        assert_eq!(aborted.counts.cli_commands.get("call"), Some(&5));
        drop(aborted);

        let after_abort = read_rollup_state(&home);
        assert_eq!(after_abort.counts.cli_commands_total, 5);
        assert_eq!(after_abort.counts.cli_commands.get("call"), Some(&5));
        assert_eq!(after_abort.counts.tool_calls_total, 2);
        assert_eq!(after_abort.counts.tool_calls.get("click"), Some(&2));
        assert_eq!(after_abort.last_flush_epoch_secs, None);
        assert_eq!(after_abort.last_flush_attempt_epoch_secs, Some(t1));
        assert_eq!(after_abort.window_started_epoch_secs, Some(t0));
        assert_eq!(after_abort.budget_events_sent, 1);

        // Within the 1h retry backoff, new increments accumulate without re-claiming.
        assert!(update_rollup_and_claim_flush(&home, t1 + 60, |counts| {
            counts.cli_commands_total += 1;
        })
        .is_none());
        assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 6);

        // Non-2xx response leaves all counts intact and advances attempt timestamp only.
        let t2 = t1 + DAILY_FLUSH_RETRY_BACKOFF_SECS;
        assert!(!record_rollup_for_identity_with(
            &home,
            &identity,
            Transport::Cli,
            t2,
            |counts| counts.cli_commands_total += 1,
            &mut |_| Ok(500),
        ));
        let after_error = read_rollup_state(&home);
        assert_eq!(after_error.counts.cli_commands_total, 7);
        assert_eq!(after_error.last_flush_epoch_secs, None);
        assert_eq!(after_error.last_flush_attempt_epoch_secs, Some(t2));
        assert_eq!(after_error.budget_events_sent, 2);

        // After backoff expires, claim flush and record concurrent increments during flight.
        let t3 = t2 + DAILY_FLUSH_RETRY_BACKOFF_SECS;
        let in_flight = update_rollup_and_claim_flush(&home, t3, |counts| {
            counts.cli_commands_total += 1;
            increment_bounded_map(&mut counts.cli_commands, "call", 1);
        })
        .expect("flush must be claimed after backoff");
        assert_eq!(in_flight.counts.cli_commands_total, 8);
        assert_eq!(in_flight.counts.cli_commands.get("call"), Some(&6));

        assert!(update_rollup_and_claim_flush(&home, t3 + 1, |counts| {
            counts.cli_commands_total += 4;
            increment_bounded_map(&mut counts.cli_commands, "call", 1);
            increment_bounded_map(&mut counts.cli_commands, "status", 3);
            counts.tool_calls_total += 1;
            increment_bounded_map(&mut counts.tool_calls, "type_text", 1);
        })
        .is_none());

        // Confirming 2xx subtracts only the claimed snapshot and removes zeroed keys.
        commit_rollup_flush(&home, &in_flight, t3);
        let after_commit = read_rollup_state(&home);
        assert_eq!(after_commit.counts.cli_commands_total, 4);
        assert_eq!(after_commit.counts.cli_commands.get("call"), Some(&1));
        assert_eq!(after_commit.counts.cli_commands.get("status"), Some(&3));
        assert_eq!(after_commit.counts.tool_calls_total, 1);
        assert!(!after_commit.counts.tool_calls.contains_key("click"));
        assert_eq!(after_commit.counts.tool_calls.get("type_text"), Some(&1));
        assert_eq!(after_commit.last_flush_epoch_secs, Some(t3));
        assert_eq!(after_commit.last_flush_attempt_epoch_secs, None);
        assert_eq!(after_commit.window_started_epoch_secs, Some(t3));

        // Duplicate confirmation is a no-op.
        commit_rollup_flush(&home, &in_flight, t3);
        assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 4);

        // reset-id while a flush is in flight ignores the stale 2xx confirmation.
        let t4 = t3 + DAILY_ROLLUP_INTERVAL_SECS;
        let stale = update_rollup_and_claim_flush(&home, t4, |counts| {
            counts.cli_commands_total += 1;
        })
        .expect("flush due after 24h");
        reset_id_in_homes(&home, None).unwrap();
        assert!(!home.join(ROLLUP_FILE_NAME).exists());
        commit_rollup_flush(&home, &stale, t4);
        assert!(!home.join(ROLLUP_FILE_NAME).exists());
        assert!(update_rollup_and_claim_flush(&home, t4 + 1, |counts| {
            counts.cli_commands_total += 2;
        })
        .is_none());
        commit_rollup_flush(&home, &stale, t4);
        assert_eq!(read_rollup_state(&home).counts.cli_commands_total, 2);
    });
}

#[cfg(unix)]
#[test]
fn rollup_refuses_symlinks_and_fifos_and_sets_private_mode() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{symlink, FileTypeExt as _, PermissionsExt as _};

    let _guard = env_lock();
    let has_temp_files = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
    };
    let identity = InstallationIdentity {
        id: uuid::Uuid::new_v4().to_string(),
        persisted: true,
    };
    let t0 = 1_700_000_000u64;
    let t1 = t0 + DAILY_ROLLUP_INTERVAL_SECS;
    let mut due_state = DailyRollupState {
        window_started_epoch_secs: Some(t0),
        ..DailyRollupState::default()
    };
    due_state.counts.cli_commands_total = 99;
    let due_json = serde_json::to_vec(&due_state).unwrap();

    with_isolated_home(|root| {
        // 1. Existing symlink at .telemetry_rollup.lock
        let home1 = root.join("case-lock-existing");
        std::fs::create_dir_all(&home1).unwrap();
        let lock_target = root.join("lock-target.txt");
        std::fs::write(&lock_target, b"keep-lock-target").unwrap();
        symlink(&lock_target, home1.join(ROLLUP_LOCK_FILE_NAME)).unwrap();
        assert!(open_lock_file(&home1, ROLLUP_LOCK_FILE_NAME).is_err());
        assert!(!has_daily_budget_available(&home1, t1));
        assert!(!reserve_daily_budget(&home1, t1));
        let mut posts = 0usize;
        assert!(!record_rollup_for_identity_with(
            &home1,
            &identity,
            Transport::Cli,
            t1,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                posts += 1;
                Ok(200)
            },
        ));
        assert_eq!(posts, 0);
        assert_eq!(std::fs::read(&lock_target).unwrap(), b"keep-lock-target");
        assert!(home1
            .join(ROLLUP_LOCK_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!has_temp_files(&home1));

        // 2. Dangling symlink at .telemetry_rollup.lock
        let home2 = root.join("case-lock-dangling");
        std::fs::create_dir_all(&home2).unwrap();
        let missing_lock_target = root.join("missing-lock-target.txt");
        symlink(&missing_lock_target, home2.join(ROLLUP_LOCK_FILE_NAME)).unwrap();
        assert!(open_lock_file(&home2, ROLLUP_LOCK_FILE_NAME).is_err());
        assert!(!record_rollup_for_identity_with(
            &home2,
            &identity,
            Transport::Cli,
            t1,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                posts += 1;
                Ok(200)
            },
        ));
        assert_eq!(posts, 0);
        assert!(missing_lock_target.symlink_metadata().is_err());
        assert!(home2
            .join(ROLLUP_LOCK_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        // 3. Existing symlink at telemetry_rollup.json (pointing to flush-due state)
        let home3 = root.join("case-rollup-existing");
        std::fs::create_dir_all(&home3).unwrap();
        let rollup_target = root.join("rollup-target.json");
        std::fs::write(&rollup_target, &due_json).unwrap();
        symlink(&rollup_target, home3.join(ROLLUP_FILE_NAME)).unwrap();
        assert!(load_rollup_state(&home3).is_err());
        assert!(write_json_atomic(&home3.join(ROLLUP_FILE_NAME), &due_state).is_err());
        assert!(!has_daily_budget_available(&home3, t1));
        assert!(!reserve_daily_budget(&home3, t1));
        assert!(!record_rollup_for_identity_with(
            &home3,
            &identity,
            Transport::Cli,
            t1,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                posts += 1;
                Ok(200)
            },
        ));
        assert_eq!(posts, 0);
        assert_eq!(std::fs::read(&rollup_target).unwrap(), due_json);
        assert!(home3
            .join(ROLLUP_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!has_temp_files(&home3));

        // 4. Dangling symlink at telemetry_rollup.json
        let home4 = root.join("case-rollup-dangling");
        std::fs::create_dir_all(&home4).unwrap();
        let missing_rollup_target = root.join("missing-rollup-target.json");
        symlink(&missing_rollup_target, home4.join(ROLLUP_FILE_NAME)).unwrap();
        assert!(load_rollup_state(&home4).is_err());
        assert!(write_json_atomic(&home4.join(ROLLUP_FILE_NAME), &due_state).is_err());
        assert!(!record_rollup_for_identity_with(
            &home4,
            &identity,
            Transport::Cli,
            t1,
            |counts| counts.cli_commands_total += 1,
            &mut |_| {
                posts += 1;
                Ok(200)
            },
        ));
        assert_eq!(posts, 0);
        assert!(missing_rollup_target.symlink_metadata().is_err());
        assert!(home4
            .join(ROLLUP_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!has_temp_files(&home4));

        // 5. FIFOs at telemetry_rollup.json and .telemetry_rollup.lock fail closed without blocking
        let home5 = root.join("case-fifo");
        std::fs::create_dir_all(&home5).unwrap();
        let rollup_fifo = home5.join(ROLLUP_FILE_NAME);
        let c_rollup_fifo = std::ffi::CString::new(rollup_fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::mkfifo(c_rollup_fifo.as_ptr(), 0o600 as libc::mode_t) },
            0
        );
        assert!(load_rollup_state(&home5).is_err());
        assert!(write_json_atomic(&rollup_fifo, &due_state).is_err());
        assert!(rollup_fifo
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(!has_temp_files(&home5));

        let lock_fifo = home5.join(ROLLUP_LOCK_FILE_NAME);
        let c_lock_fifo = std::ffi::CString::new(lock_fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::mkfifo(c_lock_fifo.as_ptr(), 0o600 as libc::mode_t) },
            0
        );
        assert!(open_lock_file(&home5, ROLLUP_LOCK_FILE_NAME).is_err());
        assert!(lock_fifo.symlink_metadata().unwrap().file_type().is_fifo());

        // 6. Newly created lock and rollup files use 0600 permissions
        let home6 = root.join("case-mode");
        assert!(update_rollup_and_claim_flush(&home6, t0, |counts| {
            counts.cli_commands_total += 1;
        })
        .is_none());
        let lock_mode = home6
            .join(ROLLUP_LOCK_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let rollup_mode = home6
            .join(ROLLUP_FILE_NAME)
            .symlink_metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);
        assert_eq!(rollup_mode, 0o600);
    });
}

#[test]
fn cli_tool_names_are_fixed_and_content_free() {
    assert_eq!(fixed_tool_name("click"), "click");
    assert_eq!(fixed_tool_name("../../private/secret"), "other");
    assert_eq!(fixed_tool_name("https://example.com/private"), "other");
}

#[test]
fn process_session_id_is_stable_and_not_written_to_disk() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        assert_eq!(process_session_id(), process_session_id());
        let on_disk = std::fs::read_dir(root.join(HOME_SUBDIRECTORY))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains("session"));
        assert!(!on_disk);
    });
}

#[test]
fn release_version_is_bounded_and_safe_for_payloads_and_marker_paths() {
    let _guard = env_lock();
    let mut env = Overrides::new();
    env.set(
        ENV_RELEASE_VERSION,
        "v1.2.3/../../private path?token=secret-and-more",
    );
    assert_eq!(release_version(), current_product_version());
    assert!(!release_version().contains("secret"));
}

#[test]
fn cli_duration_buckets_have_fixed_boundaries() {
    assert_eq!(duration_bucket(Duration::from_millis(99)), "lt_100ms");
    assert_eq!(duration_bucket(Duration::from_millis(100)), "100_499ms");
    assert_eq!(duration_bucket(Duration::from_millis(500)), "500ms_1_999ms");
    assert_eq!(duration_bucket(Duration::from_secs(2)), "2s_9_999ms");
    assert_eq!(duration_bucket(Duration::from_secs(10)), "gte_10s");
}

#[test]
fn release_versions_accept_strict_semver_and_drop_leading_v() {
    assert_eq!(strict_release_version("v1.2.3"), Some("1.2.3".into()));
    assert_eq!(
        strict_release_version("1.2.3-rc.1"),
        Some("1.2.3-rc.1".into())
    );
    assert_eq!(strict_release_version("1.2"), None);
    assert_eq!(strict_release_version("1.2.3+private"), None);
}

#[test]
fn pending_send_flush_waits_for_bounded_delivery() {
    let _guard = env_lock();
    assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
    PENDING_SENDS.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(20));
        finish_pending_send();
    });
    flush_pending(Duration::from_secs(1));
    assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
}

#[test]
fn legacy_worker_hooks_exit_cleanly_without_creating_state() {
    let _guard = env_lock();
    with_isolated_home(|root| {
        let home = root.join(HOME_SUBDIRECTORY);
        let mut env = Overrides::new();
        env.unset(ENV_CLI_COMPLETION_WORKER)
            .unset(ENV_UPDATE_EVENT_WORKER);
        assert!(!is_legacy_worker());
        env.set(ENV_CLI_COMPLETION_WORKER, "1");
        assert!(is_legacy_worker());
        env.unset(ENV_CLI_COMPLETION_WORKER)
            .set(ENV_UPDATE_EVENT_WORKER, "1");
        assert!(is_legacy_worker());
        assert_eq!(PENDING_SENDS.load(Ordering::SeqCst), 0);
        assert!(read_install_id().is_none());
        assert!(!home.join(ROLLUP_FILE_NAME).exists());
    });
}

#[test]
fn cli_command_values_are_fixed() {
    assert_eq!(fixed_cli_command("call"), "call");
    assert_eq!(fixed_cli_command("private-customer-command"), "other");
}

#[cfg(windows)]
const TEST_DETACHED_PARENT_MARKER: &str = "CUA_TELEMETRY_DETACHED_PARENT_MARKER";
#[cfg(windows)]
const TEST_DETACHED_UNICODE_MARKER: &str = "CUA_TELEMETRY_DETACHED_UNICODE_MARKER";

#[cfg(windows)]
#[test]
fn detached_telemetry_worker_grandchild() {
    if std::env::var(ENV_LIFECYCLE_WORKER).ok().as_deref() != Some("1") {
        return;
    }
    let Some(root) = std::env::var_os(TEST_CHILD_ROOT).map(PathBuf::from) else {
        return;
    };
    let observed = [
        std::env::var(ENV_LIFECYCLE_WORKER).unwrap_or_default(),
        std::env::var(TEST_DETACHED_PARENT_MARKER).unwrap_or_default(),
        std::env::var(TEST_DETACHED_UNICODE_MARKER).unwrap_or_default(),
    ]
    .join("|");
    std::fs::write(root.join("grandchild-env.txt"), observed).expect("write grandchild env");
    std::fs::write(
        root.join("grandchild-ready"),
        std::process::id().to_string(),
    )
    .expect("signal grandchild ready");
    let _ = wait_for_path(&root.join("grandchild-release"), Duration::from_secs(20));
}

#[cfg(windows)]
#[test]
fn detached_telemetry_worker_middle() {
    if std::env::var(TEST_CHILD_KIND).ok().as_deref() != Some("detached-worker-middle") {
        return;
    }
    let root = PathBuf::from(std::env::var_os(TEST_CHILD_ROOT).expect("middle root"));
    let exe = std::env::current_exe().expect("current test exe");
    if let Some(pid) = spawn_first_run_registration_worker_with_args(
        &exe,
        [
            "telemetry::tests::detached_telemetry_worker_grandchild",
            "--exact",
            "--nocapture",
        ],
    ) {
        std::fs::write(root.join("grandchild-pid"), pid.to_string()).expect("write grandchild pid");
        assert!(
            wait_for_path(&root.join("grandchild-ready"), Duration::from_secs(15)),
            "detached telemetry grandchild never became ready"
        );
    }
    println!("TELEMETRY_MIDDLE_STDOUT");
    eprintln!("TELEMETRY_MIDDLE_STDERR");
    std::process::exit(7);
}

#[cfg(windows)]
#[test]
fn detached_telemetry_worker_releases_caller_pipes_while_worker_is_alive() {
    use std::io::Read as _;
    use std::process::Stdio;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    struct Cleanup {
        root: PathBuf,
        middle: Option<Child>,
        worker_handle: Option<HANDLE>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(mut middle) = self.middle.take() {
                let _ = middle.kill();
                let _ = middle.wait();
            }
            let _ = std::fs::write(self.root.join("grandchild-release"), "1");
            if let Some(handle) = self.worker_handle.take() {
                let _ = unsafe { WaitForSingleObject(handle, 5_000) };
                let _ = unsafe { CloseHandle(handle) };
            }
        }
    }

    fn run_middle(
        root: &Path,
        cleanup: &mut Cleanup,
    ) -> (std::process::ExitStatus, String, String) {
        let mut cmd = Command::new(std::env::current_exe().expect("current test exe"));
        Overrides::apply(&mut cmd);
        cmd.args([
            "telemetry::tests::detached_telemetry_worker_middle",
            "--exact",
            "--nocapture",
        ])
        .env(TEST_CHILD_KIND, "detached-worker-middle")
        .env(TEST_CHILD_ROOT, root)
        .env(TEST_DETACHED_PARENT_MARKER, "parent-kept")
        .env(TEST_DETACHED_UNICODE_MARKER, "한글-부모값")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let mut middle = cmd.spawn().expect("spawn telemetry middle helper");
        let mut out_pipe = middle.stdout.take().expect("piped stdout");
        let mut err_pipe = middle.stderr.take().expect("piped stderr");
        let out_t = std::thread::spawn(move || {
            let mut s = String::new();
            out_pipe.read_to_string(&mut s).expect("read stdout");
            s
        });
        let err_t = std::thread::spawn(move || {
            let mut s = String::new();
            err_pipe.read_to_string(&mut s).expect("read stderr");
            s
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let drain = std::thread::spawn(move || {
            let _ = tx.send((
                out_t.join().expect("join stdout"),
                err_t.join().expect("join stderr"),
            ));
        });

        cleanup.middle = Some(middle);
        let status = wait_for_child(
            cleanup.middle.as_mut().expect("middle"),
            Duration::from_secs(15),
        )
        .expect("middle process timed out");
        cleanup.middle = None;

        let (stdout, stderr) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller pipes hung while detached telemetry worker was still alive");
        drain.join().expect("join drain");
        (status, stdout, stderr)
    }

    let _guard = env_lock();
    with_isolated_home(|root| {
        let mut cleanup = Cleanup {
            root: root.to_path_buf(),
            middle: None,
            worker_handle: None,
        };
        let (status, stdout, stderr) = run_middle(root, &mut cleanup);
        assert_eq!(status.code(), Some(7));
        assert!(stdout.contains("TELEMETRY_MIDDLE_STDOUT"));
        assert!(stderr.contains("TELEMETRY_MIDDLE_STDERR"));

        let pid: u32 = std::fs::read_to_string(root.join("grandchild-pid"))
            .expect("grandchild never became ready")
            .trim()
            .parse()
            .expect("parse grandchild pid");
        let ready_pid: u32 = std::fs::read_to_string(root.join("grandchild-ready"))
            .expect("grandchild never became ready")
            .trim()
            .parse()
            .expect("parse ready pid");
        assert_eq!(ready_pid, pid);

        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .expect("open detached grandchild");
        cleanup.worker_handle = Some(handle);
        assert_eq!(
            unsafe { WaitForSingleObject(handle, 0) },
            WAIT_TIMEOUT,
            "grandchild must still be alive when caller observes EOF"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("grandchild-env.txt")).unwrap(),
            "1|parent-kept|한글-부모값"
        );
        let _ = std::fs::write(root.join("grandchild-release"), "1");
        assert_eq!(unsafe { WaitForSingleObject(handle, 5_000) }, WAIT_OBJECT_0);
    });

    with_isolated_home(|root| {
        let mut opt_out = Overrides::new();
        opt_out.set("DO_NOT_TRACK", "1");
        let mut cleanup = Cleanup {
            root: root.to_path_buf(),
            middle: None,
            worker_handle: None,
        };
        let (status, stdout, stderr) = run_middle(root, &mut cleanup);
        assert_eq!(status.code(), Some(7));
        assert!(stdout.contains("TELEMETRY_MIDDLE_STDOUT"));
        assert!(stderr.contains("TELEMETRY_MIDDLE_STDERR"));
        assert!(
            !root.join("grandchild-pid").exists() && !root.join("grandchild-ready").exists(),
            "opted-out run must not spawn detached worker"
        );
        drop(opt_out);
    });
}
