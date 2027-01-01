//! Tier a guarantees: the schema allowlist, PII fuzzing through every
//! builder, every opt-out switch, the first-run notice rule, batching and
//! the offline spool, and the no-network guard. No test here reaches the
//! network: clients use a `MemorySink` or a loopback fake endpoint.

use cua_telemetry::events::{self, *};
use cua_telemetry::schema::{self, Kind};
use cua_telemetry::sink::{HttpSink, MemorySink, SendError, Sink};
use cua_telemetry::{Captured, Telemetry};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
    let m: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k| m.get(k).cloned()
}

fn client(home: &Path, env: &[(&str, &str)], sink: Arc<MemorySink>) -> Telemetry {
    Telemetry::builder()
        .env(env_of(env))
        .home(home)
        .sink(sink)
        .product("cli", "1.2.3")
        .foreground()
        .build()
}

/// A client with the notice already acknowledged.
fn ready(home: &Path, env: &[(&str, &str)]) -> (Telemetry, Arc<MemorySink>) {
    let sink = Arc::new(MemorySink::new());
    let t = client(home, env, sink.clone());
    t.acknowledge_notice();
    (t, sink)
}

const PII: &[&str] = &[
    "/Users/alice/Documents/secret-plan.pdf",
    "C:\\Users\\bob\\Desktop\\taxes.xlsx",
    "/home/carol/.ssh/id_ed25519",
    "alice@example.com",
    "bob.smith+cua@corp.example.org",
    "alices-macbook-pro.local",
    "build-host-17.internal.corp",
    "192.168.1.44",
    "2001:db8::8a2e:370:7334",
    "https://mail.example.com/inbox?user=alice",
    "Inbox (3) - alice@example.com - Gmail",
    "Q3 Salary Review.docx - Word",
    "com.acme.SecretInternalApp",
    "my-private-sandbox-name",
    "ghcr.io/acme-corp/internal-image:prod",
    "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    "password123!",
    "rm -rf ~/work && echo done",
    "Please book a flight to Paris for Alice",
];

/// Distinctive fragments of [`PII`] that must never appear in a payload.
const FRAGMENTS: &[&str] = &[
    "alice",
    "bob",
    "carol",
    "example",
    "secret",
    "taxes",
    "macbook",
    "build-host",
    "192.168",
    "2001:db8",
    "mail.",
    "inbox",
    "salary",
    "acme",
    "private",
    "sk-ant",
    "password",
    "rm -rf",
    "paris",
    ".local",
    "internal",
    "users",
    "home/",
    "ssh",
];

/// Every builder, fed `s` wherever it takes text.
fn all_builders(s: &str) -> Vec<Event> {
    let d = Duration::from_millis(1234);
    let info = TeleportInfo::new(
        s,
        s,
        s,
        CallerKind::EmbeddedSdk,
        CallerKindSource::SelfReported,
        s,
    );
    let mut v = vec![
        events::first_run(s),
        events::cli_command(s, Outcome::Error, Some(s), d, true, s),
        events::sandbox_created(
            &SandboxCreate {
                on: s,
                kind: s,
                runtime: s,
                image: s,
                guest_os: s,
                with_overlays: true,
                with_build: false,
            },
            Outcome::Error,
            Some(s),
            d,
        ),
        events::sandbox_deleted(s, Outcome::Ok, Some(s)),
        events::teleport_attempted(&info),
        events::teleport_completed(&info, TeleportOutcome::RequiresCuaApp, d, 3),
        events::keyvault_consent(ConsentDecision::Denied),
        events::stream_stats(&StreamStats {
            transport: s,
            codec: s,
            hw_decode: Some(true),
            avg_fps: 59.0,
            p95_latency_ms: Some(40.0),
            height: 1080,
            duration: d,
        }),
        events::agent_run_started(s, s, s, Outcome::Error, Some(s)),
        events::agent_run_completed(s, s, s, Outcome::Ok, Some(s), d),
        events::bench_run_completed(s, Some(0.42), 12, Outcome::Ok),
        events::daemon_started(s, Outcome::Ok),
        events::daemon_health(d, 3),
        events::spacesd_health(d, 0),
        events::spacesd_session_deliveries(false, 2),
        events::stream_summary(s, s, Some(true), 900, 1080, Some(40.0), d).unwrap(),
        events::app_active(),
        // Unknown experiment ids are dropped (`none`); known ones kept.
        events::app_active_with(&[s, "mobile", s], s),
        events::space_create(
            &events::SpaceCreate {
                on: s,
                guest_os: s,
                kind: s,
                last_phase: s,
                stalled: true,
                gpu: true,
                error_variant: s,
                retry_attempt: 0,
                error_subclass: "",
            },
            Outcome::Error,
            d,
        ),
        events::space_create_started(s, s, s, true),
        events::volume_setup(
            &events::VolumeSetup {
                surface: s,
                storage: s,
                add_to_finder: true,
                mount_method: s,
            },
            Outcome::Ok,
        ),
        events::host_setup(
            s,
            true,
            true,
            Outcome::Error,
            Some(s),
            &events::HostSetupDetail {
                signed_in: true,
                token_state: s,
                failed_stage: Some(s),
                http_status: Some(65535),
            },
        ),
        events::host_space_provided(s, s, Outcome::Error, Some(s)),
        events::keyvault_action(
            events::KeyvaultAction::Unlock,
            events::KeyvaultMethod::OsKeyStore,
            Outcome::Ok,
        ),
        events::presence_session(Outcome::Ok, 3, d),
    ];
    // Builders that drop unknown input return None: they must for PII.
    for opt in [
        events::api_used(s, Outcome::Ok, Some(s), d),
        events::spaces_feature_used(s),
        events::onboarding_step(s, Outcome::Ok),
        events::onboarding_page(s, "shown", "none"),
        events::onboarding_page("welcome", s, "none"),
        events::first_run_step(s, "step_viewed", "none"),
        events::first_run_step("welcome", s, "none"),
        events::space_wizard(s),
        events::persistent_agent(s, Some(s), Outcome::Ok, Some(s)),
        events::durable_agent(&DurableAgent {
            phase: s,
            session: "0123456789abcdef",
            ..Default::default()
        }),
        events::durable_agent(&DurableAgent {
            phase: "started",
            session: s,
            ..Default::default()
        }),
        events::share(s, s, Outcome::Ok, "none", "none"),
        events::app_update(s, s, s),
        events::device_enroll(s, Outcome::Ok),
        events::cloud_link(s, "aws", "oidc", "connected", Outcome::Ok),
        events::experiment(s, "mobile"),
        events::experiment("experiment_on", s),
    ] {
        assert!(opt.is_none(), "PII accepted as a vocabulary value: {s}");
    }
    v.push(events::api_used("sandbox.connect", Outcome::Ok, Some(s), d).unwrap());
    v.push(events::spaces_feature_used("teleport_drop").unwrap());
    v.push(events::onboarding_step("signed_in", Outcome::Ok).unwrap());
    v.push(events::onboarding_step("checklist_share", Outcome::Ok).unwrap());
    v.push(events::app_launched(Some(true)));
    v.push(events::app_launched(None));
    v.push(events::sign_in_failed("timeout"));
    v.push(events::sign_in_failed(s));
    // Known names with caller text wherever else a builder takes it.
    v.push(events::onboarding_page("volume", "completed", s).unwrap());
    for action in [
        "step_viewed",
        "step_completed",
        "step_failed",
        "step_skipped",
    ] {
        v.push(events::first_run_step("create_space", action, s).unwrap());
    }
    for action in [
        "step_viewed",
        "step_completed",
        "step_command_copied",
        "step_chat_picked_up",
    ] {
        v.push(events::first_run_step("ready", action, "codex").unwrap());
        v.push(events::first_run_step("ready", action, s).unwrap());
    }
    v.push(events::space_wizard("cancelled").unwrap());
    v.push(events::persistent_agent("create", Some(s), Outcome::Error, Some(s)).unwrap());
    for phase in schema::DURABLE_PHASES {
        v.push(
            events::durable_agent(&DurableAgent {
                phase,
                harness: s,
                on: s,
                attempt: u32::MAX,
                max_attempts: u32::MAX,
                reason: s,
                end: s,
                failure: s,
                failover: true,
                machines: u32::MAX,
                recovery_time_ms: u64::MAX,
                interrupted_calls: u32::MAX,
                session: "0123456789abcdef",
            })
            .unwrap(),
        );
    }
    v.push(events::share("share", s, Outcome::Ok, s, s).unwrap());
    v.push(events::share("share", "viewer", Outcome::Error, s, s).unwrap());
    v.push(events::app_update("installed", s, s).unwrap());
    v.push(events::app_update("downloaded", s, s).unwrap());
    v.push(events::device_enroll("rekey", Outcome::Ok).unwrap());
    // An account id, a region or a token in any other slot becomes a word.
    v.push(events::cloud_link("connect", s, s, s, Outcome::Error).unwrap());
    v.push(
        events::cloud_link(
            "approve",
            "aws",
            "oidc",
            "waiting-for-approval",
            Outcome::Ok,
        )
        .unwrap(),
    );
    v.push(events::experiment("experiment_off", "tcp_shares").unwrap());
    v.push(events::installer_step("installer_started", s, s, s, &[s]).unwrap());
    v.push(events::installer_step("installer_failed", s, s, "ps1", &[s, "cli"]).unwrap());
    v.push(
        events::installer_step("installer_failed", "cli", "cancelled", "sh", &["host"]).unwrap(),
    );
    v.push(events::plan_limit_shown(s, s, s));
    v.push(events::plan_limit_shown("app_create", "sessions", "team"));
    v.push(events::upgrade_link_opened(s, s, s));
    v.push(events::upgrade_link_opened("cli_limit", "", "pro"));
    v.push(
        events::agent_join_phase(
            "session_ready",
            "claude-code",
            "linux_container",
            true,
            4200,
            "0123456789abcdef",
            "none",
            "none",
        )
        .unwrap(),
    );
    v.push(
        events::agent_join_phase(
            "install_done",
            s,
            s,
            false,
            99_999_999,
            "0123456789abcdef",
            s,
            s,
        )
        .unwrap(),
    );
    v.push(
        events::agent_join_phase(
            "failed",
            "hermes",
            "macos_vm",
            true,
            10,
            "0123456789abcdef",
            "none",
            "auth",
        )
        .unwrap(),
    );
    assert!(
        events::agent_join_phase(
            s,
            "hermes",
            "macos_vm",
            true,
            10,
            "0123456789abcdef",
            "none",
            "none"
        )
        .is_none()
    );
    v.push(events::agent_signin_imported("codex", Some("device-code")));
    v.push(events::agent_signin_imported(
        "claude-code",
        Some("claude-login-keychain"),
    ));
    v.push(events::agent_signin_imported(s, Some(s)));
    v.push(events::agent_signin_refused("claude-code", "not_signed_in"));
    v.push(events::agent_signin_refused(s, s));
    v.push(events::repo_cache("hit", "local", 80_000_000, 4, "none").unwrap());
    v.push(events::repo_cache("fallback", "network", 0, 0, "verify_failed").unwrap());
    v.push(
        events::repo_cache(
            "miss",
            "https://github.com/o/r",
            1 << 60,
            1 << 60,
            "/Users/me/x",
        )
        .unwrap(),
    );
    assert!(events::repo_cache("https://github.com/o/r", "local", 0, 0, "none").is_none());
    v.push(events::connection_changed(
        "deepseek", "api_key", "connect", "ok",
    ));
    v.push(events::connection_changed(s, s, s, s));
    v.push(events::agent_used_space("space_bash").unwrap());
    v.push(events::agent_used_space("computer_click").unwrap());
    assert!(events::installer_step(s, "cli", "network", "sh", &[]).is_none());
    assert!(events::agent_used_space(s).is_none());
    v
}

/// A client that may send every event (product per event).
fn preview_all(home: &Path, ev: &Event) -> Value {
    let spec = schema::spec(ev.name).unwrap();
    let t = Telemetry::builder()
        .env(env_of(&[]))
        .home(home)
        .sink(Arc::new(MemorySink::new()))
        .product(spec.products[0], "0.1.0")
        .foreground()
        .build();
    t.preview(ev)
        .unwrap_or_else(|e| panic!("{} failed validation: {e}", ev.name))
}

#[test]
fn every_builder_output_validates_against_the_declared_schema() {
    let home = tempfile::tempdir().unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for ev in all_builders("linux:24.04") {
        preview_all(home.path(), &ev);
        seen.insert(ev.name);
    }
    // Every declared event has a builder under test.
    for spec in schema::EVENTS {
        assert!(seen.contains(spec.name), "no builder covers {}", spec.name);
    }
}

#[test]
fn schema_allowlist_rejects_any_undeclared_property_or_value() {
    let home = tempfile::tempdir().unwrap();
    let ev = events::sandbox_deleted("local", Outcome::Ok, None);
    let ok = preview_all(home.path(), &ev);
    let props = ok["properties"].as_object().unwrap().clone();
    assert!(schema::validate(ev.name, &props).is_ok());

    for extra in [
        "path",
        "hostname",
        "user",
        "window_title",
        "url",
        "prompt",
        "$ip",
    ] {
        let mut p = props.clone();
        p.insert(extra.into(), Value::from("x"));
        assert_eq!(
            schema::validate(ev.name, &p),
            Err(schema::SchemaError::UndeclaredProperty(extra.into()))
        );
    }
    let mut p = props.clone();
    p.insert("location".into(), Value::from("/Users/alice"));
    assert!(matches!(
        schema::validate(ev.name, &p),
        Err(schema::SchemaError::BadValue(_))
    ));
    let mut p = props.clone();
    p.insert("$geoip_disable".into(), Value::Bool(false));
    assert!(schema::validate(ev.name, &p).is_err());
    let mut p = props;
    p.remove("error_kind");
    assert!(matches!(
        schema::validate(ev.name, &p),
        Err(schema::SchemaError::MissingProperty(_))
    ));
}

#[test]
fn schema_declares_no_free_text_property() {
    let mut names = std::collections::BTreeSet::new();
    for spec in schema::EVENTS {
        assert!(spec.name.starts_with("cua_"), "{}", spec.name);
        assert!(names.insert(spec.name), "duplicate event {}", spec.name);
        assert!(spec.sample_rate > 0.0 && spec.sample_rate <= 1.0);
        let mut props = std::collections::BTreeSet::new();
        for p in schema::COMMON.iter().chain(spec.props) {
            assert!(props.insert(p.name), "{}: duplicate {}", spec.name, p.name);
            assert!(!p.doc.is_empty());
            // Only closed kinds exist; check enum vocabularies hold no
            // path, URL or address-like values.
            if let Kind::Enum(v) | Kind::Set(v) = p.kind {
                for x in v {
                    assert!(
                        !x.contains('/') && !x.contains('@') && !x.contains(' '),
                        "{x}"
                    );
                }
            }
        }
    }
}

#[test]
fn pii_never_reaches_a_payload_through_any_builder() {
    let home = tempfile::tempdir().unwrap();
    for pii in PII {
        for variant in [pii.to_string(), pii.to_uppercase(), format!("  {pii}\n")] {
            for ev in all_builders(&variant) {
                let payload = preview_all(home.path(), &ev);
                let text = payload.to_string().to_lowercase();
                for f in FRAGMENTS {
                    assert!(
                        !text.contains(f),
                        "{}: fragment {f:?} of {pii:?} leaked: {text}",
                        ev.name
                    );
                }
            }
        }
    }
}

#[test]
fn classifiers_keep_catalog_values_and_coarsen_everything_else() {
    assert_eq!(
        events::image_id("ghcr.io/trycua/linux:24.04"),
        "linux:24.04"
    );
    assert_eq!(events::image_id("linux:24.04"), "linux:24.04");
    assert_eq!(
        events::image_id("ghcr.io/trycua/linux:24.04@sha256:abc"),
        "linux:24.04"
    );
    assert_eq!(events::image_id("ghcr.io/acme/app:1"), "custom");
    assert_eq!(events::image_id(""), "none");
    assert_eq!(events::location("direct:10.0.0.5:3211"), "direct");
    assert_eq!(events::location("my-own-provider"), "other");
    assert_eq!(events::runtime("gvisor"), "gvisor");
    assert_eq!(events::runtime("acme-vm"), "provider");
    assert_eq!(events::teleport_app("chrome"), "chrome");
    assert_eq!(events::teleport_app("com.acme.Secret"), "other");
    assert_eq!(events::error_kind("InvalidArgument"), "invalid_argument");
    assert_eq!(events::error_kind("invalid argument: /Users/x"), "other");
    assert_eq!(events::harness("claude-code"), "claude-code");
    assert_eq!(events::taskset("/Users/alice/tasks"), "custom");
    assert_eq!(events::score_bucket(Some(0.5)), "50_74");
    assert_eq!(events::count_bucket(7), "5_9");
}

#[test]
fn self_reported_caller_kind_never_claims_a_signature() {
    for p in schema::SDK_PRODUCTS {
        assert_eq!(CallerKind::self_reported(p), CallerKind::EmbeddedSdk);
    }
    for p in ["cli", "spaces_app", "daemon"] {
        assert_eq!(CallerKind::self_reported(p), CallerKind::Unknown);
    }
}

// ---------------------------------------------------------------------------
// Switches
// ---------------------------------------------------------------------------

fn sends_nothing(home: &Path, env: &[(&str, &str)]) {
    let (t, sink) = ready(home, env);
    assert!(!t.is_enabled(), "{env:?} should disable telemetry");
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::Disabled
    );
    t.flush(Duration::from_secs(1));
    assert!(sink.batches().is_empty());
    let dir = home.join("telemetry");
    assert!(
        !dir.join("install_id").exists(),
        "an id was created while off"
    );
    assert!(!dir.join("salt").exists());
    assert!(t.salted_hash("space", "x").is_none());
}

#[test]
fn do_not_track_disables_everything_and_wins_over_cua_telemetry_on() {
    for v in ["1", "true", "yes"] {
        let h = tempfile::tempdir().unwrap();
        sends_nothing(h.path(), &[("DO_NOT_TRACK", v), ("CUA_TELEMETRY", "1")]);
    }
    // DO_NOT_TRACK=0 is not an opt-out.
    let h = tempfile::tempdir().unwrap();
    let (t, _) = ready(h.path(), &[("DO_NOT_TRACK", "0")]);
    assert!(t.is_enabled());
}

#[test]
fn cua_telemetry_zero_disables() {
    for v in ["0", "false", "off", "no", "OFF"] {
        let h = tempfile::tempdir().unwrap();
        sends_nothing(h.path(), &[("CUA_TELEMETRY", v)]);
    }
}

#[test]
fn legacy_switches_disable() {
    let h = tempfile::tempdir().unwrap();
    sends_nothing(h.path(), &[("CUA_TELEMETRY_ENABLED", "false")]);
    let h = tempfile::tempdir().unwrap();
    sends_nothing(h.path(), &[("CUA_TELEMETRY_DISABLED", "1")]);
}

/// As with `CUA_TELEMETRY`: somebody set the switch, so a word it does not
/// know is not a yes. Blank is not set, and neither turns telemetry on.
#[test]
fn legacy_switches_with_an_unknown_word_disable() {
    for (name, v) in [
        ("CUA_TELEMETRY_ENABLED", "never"),
        ("CUA_TELEMETRY_ENABLED", "n"),
        ("CUA_TELEMETRY_DISABLED", "y"),
        ("CUA_TELEMETRY_DISABLED", "2"),
    ] {
        let h = tempfile::tempdir().unwrap();
        sends_nothing(h.path(), &[(name, v)]);
    }
    for (name, v) in [
        ("CUA_TELEMETRY_ENABLED", " "),
        ("CUA_TELEMETRY_ENABLED", "true"),
        ("CUA_TELEMETRY_DISABLED", ""),
        ("CUA_TELEMETRY_DISABLED", "0"),
    ] {
        let h = tempfile::tempdir().unwrap();
        let (t, _) = ready(h.path(), &[(name, v)]);
        assert!(t.is_enabled(), "{name}={v:?}");
        sends_nothing(h.path(), &[(name, v), ("CI", "true")]);
    }
}

/// An empty `HOME` (a service, a container) does not hide the opt-out in the
/// home folder `USERPROFILE` names.
#[test]
fn an_empty_home_falls_through_to_the_profile_folder() {
    let h = tempfile::tempdir().unwrap();
    let profile = h.path().to_str().unwrap();
    let env = env_of(&[("HOME", ""), ("USERPROFILE", profile)]);
    let home = cua_telemetry::config::cua_home(&env);
    assert_eq!(home, Some(h.path().join(".cua")));
}

/// An environment value that is not UTF-8 is set, not missing.
#[cfg(unix)]
#[test]
fn switches_that_are_not_utf8_count_as_set() {
    use std::os::unix::ffi::OsStrExt as _;
    const CHILD: &str = "CUA_TELEMETRY_TEST_NOT_UTF8";
    let bad = std::ffi::OsStr::from_bytes(b"\xffyes");
    if std::env::var_os(CHILD).is_some() {
        use cua_telemetry::config::{cua_home, decide, process_env};
        let home = cua_home(&process_env);
        let decision = decide(&process_env, home.as_deref());
        assert!(!decision.enabled, "{decision:?}");
        return;
    }
    let h = tempfile::tempdir().unwrap();
    for name in [
        "DO_NOT_TRACK",
        "CUA_TELEMETRY",
        "CUA_TELEMETRY_ENABLED",
        "CUA_TELEMETRY_DISABLED",
        // The opt-out may be in a folder this process cannot name.
        "CUA_HOME",
        "HOME",
    ] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "switches_that_are_not_utf8_count_as_set"])
            .env_clear()
            .env("HOME", h.path())
            .env(CHILD, "1")
            .env(name, bad);
        let out = child.output().unwrap();
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn config_file_switch_disables_and_is_what_the_cli_and_app_write() {
    let h = tempfile::tempdir().unwrap();
    // What `cua config set telemetry off`, `cua telemetry off` and the
    // Spaces app setting write: `[telemetry] enabled = "off"`.
    std::fs::write(
        h.path().join("config.toml"),
        "[default]\non = \"cloud\"\n\n[telemetry]\nenabled = \"off\"\n",
    )
    .unwrap();
    sends_nothing(h.path(), &[]);

    let h = tempfile::tempdir().unwrap();
    std::fs::write(h.path().join("config.toml"), "[default]\non = \"cloud\"\n").unwrap();
    let (t, _) = ready(h.path(), &[]);
    assert!(t.is_enabled());
    t.set_enabled(false).unwrap();
    assert!(!t.is_enabled());
    let text = std::fs::read_to_string(h.path().join("config.toml")).unwrap();
    assert!(
        text.contains("on = \"cloud\""),
        "other settings kept: {text}"
    );
    assert!(text.contains("enabled = \"off\""));
    sends_nothing(h.path(), &[]);
    // The environment still wins over the file.
    let (t, _) = ready(h.path(), &[("CUA_TELEMETRY", "1")]);
    assert!(t.is_enabled());
    t.set_enabled(true).unwrap();
    let (t, _) = ready(h.path(), &[]);
    assert!(t.is_enabled());
}

#[test]
fn ci_defaults_off_and_is_marked_when_explicitly_enabled() {
    for var in ["CI", "GITHUB_ACTIONS", "BUILDKITE", "GITLAB_CI"] {
        let h = tempfile::tempdir().unwrap();
        sends_nothing(h.path(), &[(var, "true")]);
        let (t, _) = ready(h.path(), &[(var, "true")]);
        assert_eq!(t.status().source_kind, "ci");
    }
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[("CI", "true"), ("CUA_TELEMETRY", "1")]);
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::Queued
    );
    t.flush(Duration::from_secs(1));
    let evs = sink.events();
    let ev = evs
        .iter()
        .find(|e| e["event"] == "cua_sandbox_deleted")
        .unwrap();
    assert_eq!(ev["properties"]["is_ci"], true);
}

#[test]
fn turning_off_drops_queued_events_and_the_spool() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    sink.set_failing(true);
    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t.flush(Duration::from_secs(1));
    assert!(t.spooled() > 0);
    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t.set_enabled(false).unwrap();
    assert_eq!(t.queued(), 0);
    assert_eq!(t.spooled(), 0);
}

// ---------------------------------------------------------------------------
// Notice, identity, batching
// ---------------------------------------------------------------------------

#[test]
fn nothing_is_sent_before_the_first_run_notice_was_shown() {
    let h = tempfile::tempdir().unwrap();
    let sink = Arc::new(MemorySink::new());
    let t = client(h.path(), &[], sink.clone());
    assert!(!t.notice_shown());
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::NoticePending
    );
    assert!(
        t.notice_shown(),
        "the notice was shown (stderr) and recorded"
    );
    t.flush(Duration::from_secs(1));
    assert!(sink.batches().is_empty());
    assert!(!h.path().join("telemetry/install_id").exists());

    // The next process sends, plus the one-time first-run event.
    let t = client(
        h.path(),
        &[("CUA_INSTALL_CHANNEL", "homebrew")],
        sink.clone(),
    );
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::Queued
    );
    t.flush(Duration::from_secs(1));
    let names: Vec<String> = sink
        .events()
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["cua_first_run", "cua_sandbox_deleted"]);
    assert_eq!(
        sink.events()[0]["properties"]["install_channel"],
        "homebrew"
    );
    // Only once per install.
    let t = client(h.path(), &[], sink.clone());
    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t.flush(Duration::from_secs(1));
    assert_eq!(
        sink.events()
            .iter()
            .filter(|e| e["event"] == "cua_first_run")
            .count(),
        1
    );
}

/// install.sh / install.ps1 record their channel in the state dir, so the
/// first-run event names it even when the env var is gone; an unknown value
/// never leaves the machine verbatim.
#[test]
fn first_run_reads_the_installer_channel_file() {
    for (recorded, reported) in [
        ("install_script\n", "install_script"),
        ("/home/alice", "unknown"),
    ] {
        let h = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(h.path().join("telemetry")).unwrap();
        std::fs::write(h.path().join("telemetry/install_channel"), recorded).unwrap();
        let (t, sink) = ready(h.path(), &[]);
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
        t.flush(Duration::from_secs(1));
        let first_run: Vec<Value> = sink
            .events()
            .into_iter()
            .filter(|e| e["event"] == "cua_first_run")
            .collect();
        assert_eq!(first_run.len(), 1);
        assert_eq!(first_run[0]["properties"]["install_channel"], reported);
    }
}

#[test]
fn external_notice_mode_waits_for_the_app_to_acknowledge() {
    let h = tempfile::tempdir().unwrap();
    let sink = Arc::new(MemorySink::new());
    let t = client(h.path(), &[], sink.clone());
    t.set_notice_mode(cua_telemetry::NoticeMode::External);
    assert_eq!(
        t.capture(events::spaces_feature_used("teleport_drop").unwrap()),
        Captured::NoticePending
    );
    assert!(!t.notice_shown());
    t.acknowledge_notice();
    t.set_product("spaces_app", "0.1.0");
    assert_eq!(
        t.capture(events::spaces_feature_used("teleport_drop").unwrap()),
        Captured::Queued
    );
}

#[test]
fn payload_envelope_is_anonymous() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    t.capture(events::sandbox_created(
        &SandboxCreate {
            on: "local",
            kind: "container",
            runtime: "gvisor",
            image: "ghcr.io/trycua/linux:24.04",
            guest_os: "linux",
            ..Default::default()
        },
        Outcome::Ok,
        None,
        Duration::from_secs(7),
    ));
    t.flush(Duration::from_secs(1));
    let body = &sink.batches()[0];
    assert_eq!(body["api_key"], cua_telemetry::sink::POSTHOG_API_KEY);
    let ev = body["batch"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "cua_sandbox_created")
        .unwrap();
    let keys: std::collections::BTreeSet<&str> =
        ev.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["distinct_id", "event", "properties", "timestamp", "uuid"]
            .into_iter()
            .collect()
    );
    let id = std::fs::read_to_string(h.path().join("telemetry/install_id")).unwrap();
    assert_eq!(ev["distinct_id"], id.trim());
    assert_eq!(id.trim().len(), 32);
    let p = &ev["properties"];
    assert_eq!(p["$geoip_disable"], true);
    assert_eq!(p["$process_person_profile"], false);
    assert!(p.get("$ip").is_none());
    assert_eq!(p["image"], "linux:24.04");
    assert_eq!(p["duration_bucket"], "5_29s");
    assert_eq!(p["product"], "cli");
    assert_eq!(p["product_version"], "1.2.3");
}

#[test]
fn reset_id_creates_a_new_identity_and_salt() {
    let h = tempfile::tempdir().unwrap();
    let (t, _) = ready(h.path(), &[]);
    let a = t.salted_hash("space", "s1").unwrap();
    assert_eq!(a.len(), 16);
    assert_eq!(
        t.salted_hash("space", "s1").unwrap(),
        a,
        "stable per install"
    );
    let id1 = std::fs::read_to_string(h.path().join("telemetry/install_id")).unwrap();
    let removed = t.reset_id().unwrap();
    assert_eq!(removed.len(), 2);
    let b = t.salted_hash("space", "s1").unwrap();
    let id2 = std::fs::read_to_string(h.path().join("telemetry/install_id")).unwrap();
    assert_ne!(a, b);
    assert_ne!(id1, id2);
    // Another install hashes the same value differently.
    let h2 = tempfile::tempdir().unwrap();
    let (t2, _) = ready(h2.path(), &[]);
    assert_ne!(t2.salted_hash("space", "s1").unwrap(), b);
}

#[test]
fn show_last_prints_exactly_what_was_sent() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    t.capture(events::keyvault_consent(ConsentDecision::Approved));
    let last = t.show_last(10);
    assert!(last.iter().any(|e| e["status"] == "queued"));
    t.flush(Duration::from_secs(1));
    let last = t.show_last(10);
    assert!(!sink.events().is_empty());
    let consent = last
        .iter()
        .find(|e| e["payload"]["event"] == "cua_keyvault_consent")
        .unwrap();
    assert_eq!(consent["status"], "sent");
    let wire = sink
        .events()
        .into_iter()
        .find(|e| e["event"] == "cua_keyvault_consent")
        .unwrap();
    assert_eq!(
        consent["payload"], wire,
        "show-last matches the wire payload"
    );
}

#[test]
fn offline_batches_are_spooled_bounded_and_retried() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    sink.set_failing(true);
    for _ in 0..10 {
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    }
    t.flush(Duration::from_secs(1));
    assert!(sink.batches().is_empty());
    let spooled = t.spooled();
    assert!(spooled >= 10, "spooled {spooled}");
    // A later process delivers the spool.
    sink.set_failing(false);
    let (t2, sink2) = ready(h.path(), &[]);
    t2.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t2.flush(Duration::from_secs(1));
    assert!(sink2.events().len() > spooled);
    assert_eq!(t2.spooled(), 0);
    // Bounded.
    let (t3, sink3) = ready(h.path(), &[]);
    sink3.set_failing(true);
    for _ in 0..600 {
        t3.capture(events::sandbox_deleted("local", Outcome::Ok, None));
        if t3.queued() >= 50 {
            t3.send_once();
        }
    }
    t3.flush(Duration::from_secs(2));
    assert!(t3.spooled() <= cua_telemetry::client::MAX_SPOOL);
}

#[test]
fn sampling_and_rate_limits_bound_volume() {
    let h = tempfile::tempdir().unwrap();
    let (t, _) = ready(h.path(), &[]);
    let mut queued = 0;
    for _ in 0..400 {
        let s = StreamStats {
            transport: "quic",
            codec: "h264",
            ..Default::default()
        };
        if t.capture(events::stream_stats(&s)) == Captured::Queued {
            queued += 1;
        }
        if t.queued() >= 50 {
            t.send_once();
        }
    }
    // Sample rate 0.5 (+ the first-run event path is separate).
    assert!((120..=280).contains(&queued), "queued {queued}");
    let mut limited = false;
    for _ in 0..1000 {
        if t.capture(events::sandbox_deleted("local", Outcome::Ok, None)) == Captured::RateLimited {
            limited = true;
            break;
        }
        if t.queued() >= 50 {
            t.send_once();
        }
    }
    assert!(limited, "per-process hourly cap applies");
}

#[test]
fn capture_never_blocks_on_a_slow_or_dead_endpoint() {
    // A loopback port that accepts but never answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let h = tempfile::tempdir().unwrap();
    let t = Telemetry::builder()
        .env(env_of(&[]))
        .home(h.path())
        .sink(Arc::new(HttpSink::new(
            format!("http://{addr}/batch/"),
            true,
        )))
        .product("cli", "1.0.0")
        .build();
    t.acknowledge_notice();
    // The endpoint never answers, so a capture or flush that waited on it
    // would take the sink's whole send timeout (3 s) or more. Bound the
    // elapsed time just under that: it separates blocking from not blocking
    // without a wall-clock budget a loaded runner can exceed.
    let ceiling = cua_telemetry::sink::SEND_TIMEOUT - Duration::from_millis(500);
    let start = std::time::Instant::now();
    for _ in 0..20 {
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    }
    assert!(start.elapsed() < ceiling, "capture blocked");
    let start = std::time::Instant::now();
    t.flush(Duration::from_millis(300));
    assert!(start.elapsed() < ceiling, "flush exceeded its budget");
    drop(listener);
}

// ---------------------------------------------------------------------------
// No network in tests
// ---------------------------------------------------------------------------

#[test]
fn test_runs_forbid_the_network_and_disable_telemetry() {
    // libs/cua/.cargo/config.toml sets these for every cargo-started
    // process; removing them must fail this test.
    assert_eq!(std::env::var("CUA_TELEMETRY").as_deref(), Ok("0"));
    assert_eq!(
        std::env::var("CUA_TELEMETRY_FORBID_NETWORK").as_deref(),
        Ok("1")
    );
    assert!(!cua_telemetry::global().is_enabled());
    assert!(cua_telemetry::config::network_forbidden(
        &cua_telemetry::config::process_env
    ));
}

#[test]
fn forbidden_network_refuses_real_endpoints_without_connecting() {
    let before = cua_telemetry::sink::forbidden_attempts();
    let sink = HttpSink::new(cua_telemetry::sink::DEFAULT_ENDPOINT, true);
    assert_eq!(
        sink.send(&serde_json::json!({"batch": []})),
        Err(SendError::Forbidden)
    );
    assert_eq!(cua_telemetry::sink::forbidden_attempts(), before + 1);
    for url in [
        "https://eu.i.posthog.com/batch/",
        "http://127.evil.example/",
        "http://localhost.example.com/",
    ] {
        assert!(!cua_telemetry::sink::is_loopback_url(url), "{url}");
    }
    for url in [
        "http://127.0.0.1:9/x",
        "http://localhost:1/",
        "http://[::1]:5/",
    ] {
        assert!(cua_telemetry::sink::is_loopback_url(url), "{url}");
    }
}

#[test]
fn http_sink_posts_the_batch_to_a_loopback_fake_endpoint() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        // Bounded read: until the client goes quiet or 1 MiB.
        s.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        while buf.len() < (1 << 20) {
            match s.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .unwrap();
        String::from_utf8_lossy(&buf).to_string()
    });
    let h = tempfile::tempdir().unwrap();
    let t = Telemetry::builder()
        .env(env_of(&[]))
        .home(h.path())
        .sink(Arc::new(HttpSink::new(
            format!("http://{addr}/batch/"),
            true,
        )))
        .product("cli", "1.0.0")
        .foreground()
        .build();
    t.acknowledge_notice();
    t.capture(events::keyvault_consent(ConsentDecision::Requested));
    t.flush(Duration::from_secs(5));
    let req = server.join().unwrap();
    assert!(req.starts_with("POST /batch/ "), "{req}");
    assert!(req.contains("cua_keyvault_consent"));
    assert!(req.contains("\"$geoip_disable\":true"), "{req}");
}

#[test]
fn a_switch_flipped_elsewhere_applies_after_refresh_and_clears_the_spool() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    sink.set_failing(true);
    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t.flush(Duration::from_secs(1));
    assert!(t.spooled() > 0);
    // Another process (the CLI's `cua config set telemetry off`, the app).
    std::fs::write(
        h.path().join("config.toml"),
        "[telemetry]\nenabled = \"off\"\n",
    )
    .unwrap();
    t.refresh();
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::Disabled
    );
    assert_eq!(t.spooled(), 0);
}

/// A failed sign-in's `failed_step` comes from its fixed kind only, is
/// always a word of the schema, and is `none` on every other step.
#[test]
fn sign_in_failed_step_keeps_its_vocabulary() {
    for (kind, want) in [
        ("transport", "reach_service"),
        ("http", "reach_service"),
        ("timeout", "confirm_in_browser"),
        ("permission_denied", "confirm_in_browser"),
        ("unauthenticated", "exchange_code"),
        ("internal", "save_session"),
        ("cancelled", "cancelled"),
        ("other", "unknown"),
        ("ellie@example.com", "unknown"),
    ] {
        let e = events::sign_in_failed(kind);
        let step = e.props["failed_step"].as_str().unwrap().to_string();
        assert_eq!(step, want, "{kind}");
        assert!(schema::SIGN_IN_STEPS.contains(&step.as_str()));
        assert!(!serde_json::to_string(&e.props).unwrap().contains("ellie"));
    }
    let ok = events::onboarding_step("signed_in", Outcome::Ok).unwrap();
    assert_eq!(ok.props["failed_step"], "none");
    assert_eq!(
        events::app_launched(Some(true)).props["failed_step"],
        "none"
    );
}

/// The "Telemetry and privacy" pages list every event and every property
/// the schema declares, so nothing is sent that the docs do not name.
/// `failed_step` is derived from the failure's fixed words, never text; it
/// is always a word of the schema, and `none` unless the create failed.
#[test]
fn space_create_failed_step_keeps_its_vocabulary() {
    let create = |outcome, phase, variant, error_subclass, guest_os, kind| {
        events::space_create(
            &events::SpaceCreate {
                on: "local",
                guest_os,
                kind,
                last_phase: phase,
                stalled: false,
                gpu: false,
                error_variant: variant,
                retry_attempt: 0,
                error_subclass,
            },
            outcome,
            Duration::from_secs(30),
        )
    };
    let step = |e: &events::Event| e.props["failed_step"].clone();
    let err = Outcome::Error;
    // A cause names its step, whatever the phase.
    assert_eq!(
        step(&create(
            err,
            "preparing",
            "runtime",
            "runtime_not_signed",
            "macos",
            "vm"
        )),
        "start_runtime"
    );
    assert_eq!(
        step(&create(
            err,
            "preparing",
            "virtualization_unavailable",
            "",
            "macos",
            "vm"
        )),
        "check_host"
    );
    assert_eq!(
        step(&create(err, "preparing", "Env", "", "linux", "vm")),
        "connect_services"
    );
    assert_eq!(
        step(&create(
            err,
            "booting",
            "runtime",
            "vm_never_started",
            "macos",
            "vm"
        )),
        "start_vm"
    );
    assert_eq!(
        step(&create(
            err,
            "pulling",
            "runtime",
            "runtime_api_error",
            "macos",
            "vm"
        )),
        "start_runtime"
    );
    assert_eq!(
        step(&create(
            err,
            "pulling",
            "ImagePullNetwork",
            "runtime_api_error",
            "macos",
            "vm"
        )),
        "pull_image"
    );
    // An engine API error before any image work is about getting the engine
    // ready; once the container is being made it is that step.
    assert_eq!(
        step(&create(
            err,
            "preparing",
            "engine_error",
            "",
            "linux",
            "container"
        )),
        "start_runtime"
    );
    assert_eq!(
        step(&create(
            err,
            "creating",
            "engine_error",
            "",
            "linux",
            "container"
        )),
        "create_container"
    );
    // Else the phase; `unknown` when it was `preparing` and no word helps.
    assert_eq!(
        step(&create(err, "creating", "runtime", "", "macos", "vm")),
        "clone_disk"
    );
    assert_eq!(
        step(&create(
            err,
            "creating",
            "runtime",
            "",
            "linux",
            "container"
        )),
        "create_container"
    );
    assert_eq!(
        step(&create(
            err,
            "waiting_for_services",
            "runtime",
            "",
            "linux",
            "vm"
        )),
        "connect_services"
    );
    assert_eq!(
        step(&create(err, "preparing", "runtime", "", "macos", "vm")),
        "unknown"
    );
    // Not a failure: none. Never free text.
    assert_eq!(
        step(&create(Outcome::Ok, "preparing", "", "", "macos", "vm")),
        "none"
    );
    assert_eq!(
        step(&create(
            Outcome::Cancelled,
            "booting",
            "",
            "",
            "macos",
            "vm"
        )),
        "none"
    );
    // Every step and subclass word the schema allows is sent as itself.
    for w in cua_telemetry::schema::ERROR_SUBCLASSES {
        let e = create(err, "preparing", "runtime", w, "macos", "vm");
        assert_eq!(e.props["error_subclass"], *w);
        assert!(cua_telemetry::schema::FAILED_STEPS.contains(&step(&e).as_str().unwrap()));
    }
    let e = create(
        err,
        "preparing",
        "runtime",
        "/Users/maya/.lume",
        "macos",
        "vm",
    );
    assert_eq!(step(&e), "unknown");
    let home = tempfile::tempdir().unwrap();
    preview_all(home.path(), &e);
}

#[test]
fn space_create_retry_fields_keep_their_vocabulary() {
    let create = |outcome, retry_attempt, error_subclass| {
        events::space_create(
            &events::SpaceCreate {
                on: "local",
                guest_os: "linux",
                kind: "container",
                last_phase: "preparing",
                stalled: false,
                gpu: false,
                error_variant: "runtime",
                retry_attempt,
                error_subclass,
            },
            outcome,
            Duration::from_secs(90),
        )
    };
    let e = create(Outcome::Error, 1, "runtime_start");
    assert_eq!(e.props["retry_attempt"], 1);
    assert_eq!(e.props["error_subclass"], "runtime_start");
    // A retried create that worked keeps the cause it recovered from.
    let ok = create(Outcome::Ok, 1, "pull_interrupted");
    assert_eq!(ok.props["outcome"], "ok");
    assert_eq!(ok.props["error_subclass"], "pull_interrupted");
    // The other agent's Local Network words are allowed.
    for w in ["local_network_denied", "local_network_vpn"] {
        assert_eq!(create(Outcome::Error, 0, w).props["error_subclass"], w);
    }
    // Never more than one retry, never free text, never a cancel's cause.
    assert_eq!(create(Outcome::Error, 7, "").props["retry_attempt"], 1);
    assert_eq!(
        create(Outcome::Error, 0, "/Users/maya/.lume: denied").props["error_subclass"],
        "none"
    );
    assert_eq!(
        create(Outcome::Cancelled, 0, "runtime_start").props["error_subclass"],
        "none"
    );
    let home = tempfile::tempdir().unwrap();
    for e in [e, ok] {
        preview_all(home.path(), &e);
    }
}

#[test]
fn docs_page_names_every_event_and_property() {
    let page = concat!(
        include_str!("../../../../../docs/content/docs/cua-sdk/concepts/telemetry.mdx"),
        include_str!("../../../../../docs/content/docs/cua-sdk/concepts/telemetry-events.mdx"),
        include_str!("../../../../../docs/content/docs/cua-sdk/concepts/telemetry-counting.mdx"),
    );
    for spec in schema::EVENTS {
        assert!(
            page.contains(&format!("`{}`", spec.name)),
            "docs miss event {}",
            spec.name
        );
        for p in spec.props {
            assert!(
                page.contains(&format!("`{}`", p.name)),
                "docs miss property {} of {}",
                p.name,
                spec.name
            );
        }
    }
    for p in schema::COMMON {
        if !p.name.starts_with('$') {
            assert!(
                page.contains(&format!("`{}`", p.name)),
                "docs miss common {}",
                p.name
            );
        }
    }
    for kind in schema::CALLER_KINDS {
        assert!(
            page.contains(&format!("`{kind}`")),
            "docs miss caller kind {kind}"
        );
    }
    assert!(!page.contains('\u{2014}'), "no em dashes in docs");
}

#[test]
fn activation_builders_keep_vocabulary_and_coarsen_the_rest() {
    let d = Duration::from_secs(47);
    let e = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "linux",
            kind: "container",
            last_phase: "pulling",
            stalled: true,
            gpu: false,
            error_variant: "InsufficientDisk",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Ok,
        d,
    );
    // Success never names a phase, a stall, or the variant.
    assert_eq!(e.props["failed_phase"], "none");
    assert_eq!(e.props["stalled"], false);
    assert_eq!(e.props["error_kind"], "none");
    assert_eq!(e.props["time_bucket"], "40_59s");
    let e = events::space_create(
        &events::SpaceCreate {
            on: "cloud",
            guest_os: "windows",
            kind: "vm",
            last_phase: "none",
            stalled: false,
            gpu: true,
            error_variant: "",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Error,
        Duration::from_secs(4000),
    );
    assert_eq!(e.props["failed_phase"], "other");
    assert_eq!(e.props["error_kind"], "other");
    assert_eq!(e.props["time_bucket"], "gte_30m");
    // Cua Cloud has ended: never reported as `cloud` any more.
    assert_eq!(e.props["location"], "other");
    assert_eq!(e.props["gpu"], true);
    let disk = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "macos",
            kind: "vm",
            last_phase: "pulling",
            stalled: false,
            gpu: false,
            error_variant: "InsufficientDisk",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Error,
        d,
    );
    assert_eq!(disk.props["error_kind"], "insufficient_disk");
    // The causes the Spaces app reads from a failure's text.
    for (variant, kind) in [
        ("LocalNetwork", "local_network"),
        // The cause words for its subclasses stand for it.
        ("local_network_denied", "local_network"),
        ("local_network_vpn", "local_network"),
        ("VmLimit", "vm_limit"),
        // The cause words the app core sends as they are.
        ("image_pull_not_found", "image_pull_not_found"),
        ("image_pull_auth", "image_pull_auth"),
        ("image_pull_tls", "image_pull_tls"),
        ("image_pull_network", "image_pull_network"),
        ("image_pull_rate_limited", "image_pull_rate_limited"),
        ("vm_boot_timeout", "vm_boot_timeout"),
        ("services_unreachable", "services_unreachable"),
        ("virtualization_unavailable", "virtualization_unavailable"),
        ("quota_exceeded", "quota_exceeded"),
        ("runtime_not_running", "runtime_not_running"),
        // A failure never reports `none`.
        ("none", "other"),
        ("", "other"),
    ] {
        let e = events::space_create(
            &events::SpaceCreate {
                on: "local",
                guest_os: "macos",
                kind: "vm",
                last_phase: "waiting_for_services",
                stalled: false,
                gpu: false,
                error_variant: variant,
                retry_attempt: 0,
                error_subclass: "",
            },
            Outcome::Error,
            d,
        );
        assert_eq!(e.props["error_kind"], kind);
    }
    let stalled = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "linux",
            kind: "vm",
            last_phase: "pulling",
            stalled: true,
            gpu: false,
            error_variant: "",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Error,
        d,
    );
    assert_eq!(stalled.props["error_kind"], "timeout");
    let transport = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "linux",
            kind: "vm",
            last_phase: "pulling",
            stalled: true,
            gpu: false,
            error_variant: "Transport",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Error,
        d,
    );
    assert_eq!(transport.props["error_kind"], "transport");
    let sentence = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "linux",
            kind: "vm",
            last_phase: "pulling",
            stalled: false,
            gpu: false,
            error_variant: "the disk filled up",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Error,
        d,
    );
    assert_eq!(sentence.props["error_kind"], "other");
    // A cancel names the phase it was cancelled in, and is never a stall.
    let c = events::space_create(
        &events::SpaceCreate {
            on: "local",
            guest_os: "macos",
            kind: "vm",
            last_phase: "pulling",
            stalled: true,
            gpu: true,
            error_variant: "InsufficientDisk",
            retry_attempt: 0,
            error_subclass: "",
        },
        Outcome::Cancelled,
        Duration::from_secs(25),
    );
    assert_eq!(c.props["outcome"], "cancelled");
    assert_eq!(c.props["failed_phase"], "pulling");
    assert_eq!(c.props["stalled"], false);
    assert_eq!(c.props["error_kind"], "none");
    assert_eq!(c.props["time_bucket"], "20_39s");
    let s = events::space_create_started("cloud", "windows", "vm", true);
    assert_eq!(
        (&s.props["location"], &s.props["gpu"]),
        (&serde_json::json!("other"), &serde_json::json!(true))
    );
    let v = events::volume_setup(
        &events::VolumeSetup {
            surface: "onboarding",
            storage: "s3",
            add_to_finder: true,
            mount_method: "FSKit",
        },
        Outcome::Ok,
    );
    assert_eq!(v.props["mount_method"], "fskit");
    assert_eq!(v.props["storage"], "s3");
    assert_eq!(
        events::host_setup("RELAY", false, true, Outcome::Ok, None, &Default::default()).props["profile"],
        "spare"
    );
    // A failure says where it stopped and what the server answered; the
    // token itself never appears (only whether there was one).
    let failed = events::host_setup(
        "relay",
        true,
        false,
        Outcome::Error,
        Some("Unauthenticated"),
        &events::HostSetupDetail {
            signed_in: true,
            token_state: "expired",
            failed_stage: Some("register"),
            http_status: Some(401),
        },
    );
    assert_eq!(failed.props["signed_in"], true);
    assert_eq!(failed.props["token_state"], "expired");
    assert_eq!(failed.props["failed_stage"], "register");
    assert_eq!(failed.props["http_status"], 401);
    assert_eq!(failed.props["error_kind"], "unauthenticated");
    assert_eq!(
        events::share("unshare", "editor", Outcome::Ok, "none", "none")
            .unwrap()
            .props["role"],
        "none"
    );
    assert_eq!(
        events::share("share", "viewer", Outcome::Ok, "none", "none")
            .unwrap()
            .props["role"],
        "viewer"
    );
    // CUA-1855: why a share failed, in fixed words; a dismissed prompt is
    // `cancelled`, an unknown kind `other`, and an ok never carries one.
    let dismissed = events::share(
        "share",
        "viewer",
        Outcome::Cancelled,
        "presence_cancelled",
        "presence",
    )
    .unwrap();
    assert_eq!(dismissed.props["outcome"], "cancelled");
    assert_eq!(dismissed.props["error_kind"], "presence_cancelled");
    assert_eq!(dismissed.props["failed_stage"], "presence");
    let unknown =
        events::share("share", "editor", Outcome::Error, "grace@example.com", "x").unwrap();
    assert_eq!(unknown.props["error_kind"], "other");
    assert_eq!(unknown.props["failed_stage"], "other");
    let ok = events::share(
        "share",
        "editor",
        Outcome::Ok,
        "presence_denied",
        "presence",
    )
    .unwrap();
    assert_eq!(ok.props["error_kind"], "none");
    assert_eq!(ok.props["failed_stage"], "none");
    assert_eq!(
        events::persistent_agent("create", Some("hermes"), Outcome::Ok, None)
            .unwrap()
            .props["harness"],
        "hermes"
    );
    assert!(
        events::onboarding_page("welcome", "shown", "/Users/alice")
            .unwrap()
            .props["choice"]
            == "none"
    );
    assert_eq!(Outcome::from_word("cancelled"), Outcome::Cancelled);
    assert_eq!(Outcome::from_word("/Users/alice"), Outcome::Error);
}

/// The first-run funnel: the step fixes its index and version, a failure
/// names a fixed reason, and caller text never gets through.
#[test]
fn first_run_funnel_events_carry_step_index_version_and_a_fixed_reason() {
    let e = events::first_run_step("sign_in", "step_viewed", "none").unwrap();
    assert_eq!(e.name, "cua_onboarding_step_viewed");
    assert_eq!(e.props["step"], "sign_in");
    assert_eq!(e.props["step_index"], 4);
    assert_eq!(e.props["onboarding_version"], 2);
    assert!(!e.props.contains_key("reason"));
    let f = events::first_run_step("terminal", "step_failed", "/Users/alice").unwrap();
    assert_eq!(f.name, "cua_onboarding_step_failed");
    assert_eq!(f.props["step_index"], 3);
    assert_eq!(f.props["reason"], "other");
    let f = events::first_run_step("terminal", "step_failed", "install_failed").unwrap();
    assert_eq!(f.props["reason"], "install_failed");
    assert_eq!(
        events::first_run_step("welcome", "step_skipped", "none")
            .unwrap()
            .name,
        "cua_onboarding_skipped"
    );
    // An old-flow action is not a funnel event.
    assert!(events::first_run_step("welcome", "shown", "none").is_none());
}

/// The Ready screen: viewed, Done, Copy and Continue in Cua each have an
/// event that names only the agent, and nothing else gets through.
#[test]
fn ready_screen_events_name_only_a_known_agent() {
    for (action, name) in [
        ("step_viewed", "cua_onboarding_step_viewed"),
        ("step_completed", "cua_onboarding_step_completed"),
        ("step_command_copied", "cua_onboarding_command_copied"),
        ("step_chat_picked_up", "cua_onboarding_chat_picked_up"),
    ] {
        let e = events::first_run_step("ready", action, "claude_code").unwrap();
        assert_eq!(e.name, name);
        assert_eq!(e.props["step"], "ready");
        assert_eq!(e.props["step_index"], 7);
        assert_eq!(e.props["agent"], "claude_code");
        // Caller text (a command, a chat title, a path) becomes `other`.
        let e = events::first_run_step("ready", action, "claude \"fix /Users/alice/app\"").unwrap();
        assert_eq!(e.props["agent"], "other");
        assert_eq!(e.props.len(), 4, "{:?}", e.props);
    }
    // Copy and chat pickup exist only on Ready; other screens carry no agent.
    assert!(events::first_run_step("welcome", "step_command_copied", "codex").is_none());
    assert!(events::first_run_step("sign_in", "step_chat_picked_up", "codex").is_none());
    assert_eq!(
        events::first_run_step("sign_in", "step_viewed", "codex")
            .unwrap()
            .props["agent"],
        "none"
    );
    // Failed and skipped events carry no agent.
    assert!(
        !events::first_run_step("ready", "step_failed", "codex")
            .unwrap()
            .props
            .contains_key("agent")
    );
}

/// Retention: one `cua_app_active` per install per UTC day, none while
/// off, and a new one the next day.
#[test]
fn app_active_is_sent_once_per_day() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    assert_eq!(t.capture_active_on(20_000), Captured::Queued);
    assert_eq!(t.capture_active_on(20_000), Captured::AlreadyRecorded);
    // Another process the same day.
    let (t2, _) = ready(h.path(), &[]);
    assert_eq!(t2.capture_active_on(20_000), Captured::AlreadyRecorded);
    assert_eq!(t.capture_active_on(20_001), Captured::Queued);
    t.flush(Duration::from_secs(1));
    let active = sink
        .events()
        .iter()
        .filter(|e| e["event"] == "cua_app_active")
        .count();
    assert_eq!(active, 2);
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[("DO_NOT_TRACK", "1")]);
    assert_eq!(t.capture_active_on(20_000), Captured::Disabled);
    t.flush(Duration::from_secs(1));
    assert!(sink.events().is_empty());
    assert!(!h.path().join("telemetry/active_day").exists());
}

/// `experiments_on`: the Spaces app's experiments, ordered members of a
/// fixed set or `none`, kept for the day's `cua_app_active` whichever
/// product sends it; nothing written while telemetry is off.
#[test]
fn the_active_day_carries_the_experiments_that_are_on() {
    let k = Kind::Set(schema::EXPERIMENTS);
    for ok in [
        "none",
        "mobile",
        "cua_volume+mobile",
        "cua_volume+tcp_shares+mobile",
    ] {
        assert!(schema::value_ok(k, &Value::from(ok)), "{ok}");
    }
    for bad in [
        "",
        "mobile+cua_volume",
        "mobile+mobile",
        "cua_volume+",
        "+mobile",
        "none+mobile",
        "/Users/alice",
    ] {
        assert!(!schema::value_ok(k, &Value::from(bad)), "{bad}");
    }
    assert_eq!(
        events::experiments_set(&["mobile", "nope", "cua_volume", "mobile"]),
        "cua_volume+mobile"
    );
    assert_eq!(events::experiments_set(&[]), "none");

    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    assert_eq!(t.capture_active_on(20_000), Captured::Queued);
    t.set_experiments_on(&["tcp_shares", "alice@example.com"]);
    // The next day, another process of the same install.
    let (t2, sink2) = ready(h.path(), &[]);
    assert_eq!(t2.capture_active_on(20_001), Captured::Queued);
    t.flush(Duration::from_secs(1));
    t2.flush(Duration::from_secs(1));
    let sets = |s: &MemorySink| -> Vec<String> {
        s.events()
            .iter()
            .filter(|e| e["event"] == "cua_app_active")
            .map(|e| {
                e["properties"]["experiments_on"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    assert_eq!(sets(&sink), ["none"], "the first day had none");
    assert_eq!(sets(&sink2), ["tcp_shares"]);
    let h2 = tempfile::tempdir().unwrap();
    let (off, _) = ready(h2.path(), &[("DO_NOT_TRACK", "1")]);
    off.set_experiments_on(&["mobile"]);
    assert!(!h2.path().join("telemetry/experiments_on").exists());
}

/// `ui_locale`: the Spaces app's interface language, one of a fixed set
/// (anything else is `other`), kept for the day's `cua_app_active`; `en`
/// before the app says; nothing written while telemetry is off.
#[test]
fn the_active_day_carries_the_ui_locale() {
    let k = Kind::Enum(schema::UI_LOCALES);
    for ok in ["en", "zh-Hans", "ko", "pt-BR", "ja", "es", "other"] {
        assert!(schema::value_ok(k, &Value::from(ok)), "{ok}");
    }
    for bad in [
        "",
        "fr",
        "en-US",
        "zh-Hant",
        "EN",
        "/Users/alice",
        "Paris, France",
    ] {
        assert!(!schema::value_ok(k, &Value::from(bad)), "{bad}");
    }
    assert_eq!(events::ui_locale("ja"), "ja");
    assert_eq!(events::ui_locale(" pt-BR\n"), "pt-BR");
    for other in ["", "fr", "en-US", "ja-JP", "alice@example.com", "other"] {
        assert_eq!(events::ui_locale(other), "other", "{other}");
    }

    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    assert_eq!(t.capture_active_on(20_000), Captured::Queued);
    t.set_ui_locale("ko");
    // The next day, another process of the same install.
    let (t2, sink2) = ready(h.path(), &[]);
    assert_eq!(t2.capture_active_on(20_001), Captured::Queued);
    t.set_ui_locale("fr-CA");
    let (t3, sink3) = ready(h.path(), &[]);
    assert_eq!(t3.capture_active_on(20_002), Captured::Queued);
    for x in [&t, &t2, &t3] {
        x.flush(Duration::from_secs(1));
    }
    let locales = |s: &MemorySink| -> Vec<String> {
        s.events()
            .iter()
            .filter(|e| e["event"] == "cua_app_active")
            .map(|e| e["properties"]["ui_locale"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(locales(&sink), ["en"], "en before the app says");
    assert_eq!(locales(&sink2), ["ko"]);
    assert_eq!(locales(&sink3), ["other"]);
    let h2 = tempfile::tempdir().unwrap();
    let (off, _) = ready(h2.path(), &[("DO_NOT_TRACK", "1")]);
    off.set_ui_locale("ja");
    assert!(!h2.path().join("telemetry/ui_locale").exists());
}

#[test]
fn stream_summary_is_bucketed_and_needs_video() {
    let e = events::stream_summary(
        "websocket",
        "h264",
        None,
        300,
        720,
        None,
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(e.props["transport"], "websocket");
    assert_eq!(e.props["fps_bucket"], "30_49");
    assert_eq!(e.props["decode"], "none");
    assert!(e.props.values().all(|v| v.is_string()), "{:?}", e.props);
    assert!(
        events::stream_summary(
            "websocket",
            "h264",
            None,
            0,
            720,
            None,
            Duration::from_secs(10)
        )
        .is_none()
    );
    assert!(
        events::stream_summary("websocket", "h264", None, 5, 720, None, Duration::ZERO).is_none()
    );
}

/// Agent runs: one `cua_agent_run_started`, one `cua_agent_run_completed`
/// per run (whichever process sees it end first), `first_agent_run` once
/// per install, and only fixed words in any of them.
#[test]
fn agent_runs_are_recorded_once_by_the_install_that_started_them() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    assert_eq!(
        t.agent_run_started(
            "run-0000abcd",
            "claude-code",
            "local:my-private-sandbox-name",
            "spaces_tool"
        ),
        Captured::Queued
    );
    assert!(t.agent_run_pending("run-0000abcd"));
    // The marker keeps fixed words only.
    let marker =
        std::fs::read_to_string(h.path().join("telemetry/agent_runs/run-0000abcd")).unwrap();
    assert!(!marker.contains("private"), "{marker}");
    // A run this install did not start is never counted here.
    assert_eq!(
        t.agent_run_finished("run-ffffffff", Outcome::Ok, None),
        Captured::AlreadyRecorded
    );
    // Another process of the same install sees it end: recorded once.
    let (t2, sink2) = ready(h.path(), &[]);
    assert_eq!(
        t2.agent_run_finished("run-0000abcd", Outcome::Ok, None),
        Captured::Queued
    );
    assert_eq!(
        t.agent_run_finished("run-0000abcd", Outcome::Ok, None),
        Captured::AlreadyRecorded
    );
    assert!(!t.agent_run_pending("run-0000abcd"));
    // A second run: completed again, but first_agent_run never again.
    t.agent_run_started("run-0000abce", "openai-codex", "cloud", "cli");
    t.agent_run_finished("run-0000abce", Outcome::Error, Some("AgentCrashed"));
    t.agent_run_start_failed("goose", "relay", "routine", Some("Timeout"));
    t.agent_run_started("run-0000abcf", "pi", "direct", "persistent");
    t2.agent_run_started("run-0000abd0", "goose", "local", "sdk");
    t2.agent_run_finished("run-0000abd0", Outcome::Ok, None);
    t.flush(Duration::from_secs(1));
    t2.flush(Duration::from_secs(1));
    let mut all = sink.events();
    all.extend(sink2.events());
    let id = std::fs::read_to_string(h.path().join("telemetry/install_id")).unwrap();
    for e in &all {
        assert_eq!(e["distinct_id"], id.trim(), "one install");
        let text = e.to_string().to_lowercase();
        assert!(!text.contains("private"), "{text}");
    }
    let named = |n: &str| -> Vec<&Value> { all.iter().filter(|e| e["event"] == n).collect() };
    let started = named("cua_agent_run_started");
    assert_eq!(started.len(), 5);
    assert!(started.iter().any(|e| e["properties"]["outcome"] == "error"
        && e["properties"]["error_kind"] == "timeout"
        && e["properties"]["entry"] == "routine"
        && e["properties"]["location"] == "relay"));
    let completed = named("cua_agent_run_completed");
    assert_eq!(completed.len(), 3);
    let first = completed
        .iter()
        .find(|e| e["properties"]["harness"] == "claude-code")
        .unwrap();
    let p = &first["properties"];
    assert_eq!(p["location"], "local");
    assert_eq!(p["entry"], "spaces_tool");
    assert_eq!(p["outcome"], "ok");
    assert_eq!(p["error_kind"], "none");
    assert!(schema::DURATIONS.contains(&p["duration_bucket"].as_str().unwrap()));
    assert_eq!(p["event_version"], 2);
    assert!(
        completed
            .iter()
            .any(|e| e["properties"]["error_kind"] == "agent_crashed")
    );
    let steps: Vec<&Value> = named("cua_onboarding_step")
        .into_iter()
        .filter(|e| e["properties"]["step"] == "first_agent_run")
        .collect();
    assert_eq!(steps.len(), 1, "first_agent_run once per install");
}

#[test]
fn agent_runs_respect_every_opt_out_and_never_count_inside_a_run() {
    for env in [
        &[("CUA_TELEMETRY", "0")][..],
        &[("DO_NOT_TRACK", "1")][..],
        &[("CI", "true")][..],
    ] {
        let h = tempfile::tempdir().unwrap();
        let (t, sink) = ready(h.path(), env);
        assert_eq!(
            t.agent_run_started("run-00000001", "claude-code", "local", "cli"),
            Captured::Disabled
        );
        assert!(!t.agent_run_pending("run-00000001"), "no marker while off");
        t.flush(Duration::from_secs(1));
        assert!(sink.events().is_empty());
    }
    // The config switch (`cua telemetry off`, the app's Settings).
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    t.agent_run_started("run-00000002", "claude-code", "local", "cli");
    std::fs::write(
        h.path().join("config.toml"),
        "[telemetry]\nenabled = \"off\"\n",
    )
    .unwrap();
    t.refresh();
    assert_eq!(
        t.agent_run_finished("run-00000002", Outcome::Ok, None),
        Captured::Disabled
    );
    assert!(!t.agent_run_pending("run-00000002"));
    t.flush(Duration::from_secs(1));
    assert!(
        !sink
            .events()
            .iter()
            .any(|e| e["event"] == "cua_agent_run_completed")
    );
    // Inside an agent run (a Space): nothing, so the guest never counts as
    // an install that ran an agent.
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[("CUA_AGENT_RUN_ID", "run-1a2b3c4d")]);
    assert_eq!(
        t.agent_run_started("run-00000003", "claude-code", "local", "cli"),
        Captured::Disabled
    );
    assert_eq!(
        t.agent_run_finished("run-00000003", Outcome::Ok, None),
        Captured::Disabled
    );
    t.flush(Duration::from_secs(1));
    assert!(
        sink.events()
            .iter()
            .all(|e| !e["event"].as_str().unwrap().starts_with("cua_agent_run"))
    );
}

#[test]
fn agent_run_end_follows_the_published_status() {
    assert_eq!(events::agent_run_end("running", None, None), None);
    assert_eq!(events::agent_run_end("unknown", None, None), None);
    assert_eq!(
        events::agent_run_end("idle", Some("end_turn"), None),
        Some((Outcome::Ok, None))
    );
    assert_eq!(
        events::agent_run_end("idle", Some("cancelled"), None),
        Some((Outcome::Cancelled, None))
    );
    assert_eq!(
        events::agent_run_end("failed", None, Some("boom")),
        Some((Outcome::Error, Some("AgentFailed")))
    );
    assert_eq!(
        events::agent_run_end("crashed", None, None),
        Some((Outcome::Error, Some("AgentCrashed")))
    );
    assert_eq!(events::error_kind("AgentFailed"), "agent_failed");
    let cause = |t| {
        events::agent_run_end("failed", None, Some(t))
            .unwrap()
            .1
            .unwrap()
    };
    assert_eq!(cause("ANTHROPIC_API_KEY is not set"), "no_api_key");
    assert_eq!(cause("429 rate limit from provider"), "provider_error");
    assert_eq!(cause("request timed out"), "timeout");
    assert_eq!(cause("cancelled by user"), "user_cancelled");
    assert_eq!(cause("something else"), "AgentFailed");
    assert_eq!(events::error_kind("no_api_key"), "no_api_key");
    assert_eq!(events::error_kind("Agent"), "agent");
}

#[test]
fn a_failed_host_space_never_reports_no_error_kind() {
    let e = events::host_space_provided("vm", "macos", Outcome::Error, None);
    assert_eq!(e.props["error_kind"], "other");
    let e = events::host_space_provided("vm", "macos", Outcome::Error, Some("image_pull_auth"));
    assert_eq!(e.props["error_kind"], "image_pull_auth");
    let ok = events::host_space_provided("vm", "macos", Outcome::Ok, None);
    assert_eq!(ok.props["error_kind"], "none");
}

/// `cua_installer_step` is sent by install.sh and install.ps1, which build
/// the payload themselves. The fixture they are tested against
/// (`scripts/install/tests/test_install_telemetry.py`) must pass the same
/// schema check as every other event.
#[test]
fn installer_payloads_validate_against_the_declared_schema() {
    let text = include_str!("../../../../../scripts/install/tests/fixtures/installer-step.json");
    let doc: Value = serde_json::from_str(text).unwrap();
    let events = doc["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    for e in events {
        let name = e["event"].as_str().unwrap();
        assert_eq!(name, schema::event::INSTALLER_STEP);
        let props = e["properties"].as_object().unwrap();
        schema::validate(name, props).unwrap_or_else(|err| panic!("{e}: {err}"));
        let id = e["distinct_id"].as_str().unwrap();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    // The builder agrees with the fixture on the event's own properties.
    let built =
        events::installer_step("installer_failed", "cli", "checksum", "sh", &["cli"]).unwrap();
    for (k, v) in &built.props {
        assert_eq!(&events[1]["properties"][k], v, "{k}");
    }
    let built = events::installer_step(
        "installer_started",
        "cli",
        "network",
        "sh",
        &["spaces", "cli"],
    )
    .unwrap();
    assert_eq!(built.props["install_stage"], "none");
    assert_eq!(built.props["error_kind"], "none");
    assert_eq!(built.props["items"], "cli+spaces");
}

/// An agent's tool call that reached a Space: one `cua_agent_used_space`
/// per install per UTC day, only for tools that act inside a Space, never
/// while telemetry is off and never from inside an agent run's Space.
#[test]
fn agent_used_space_is_sent_once_per_day_for_space_tools_only() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    assert!(matches!(
        t.capture_agent_used_space_on(20_000, "list_spaces"),
        Captured::Invalid(_)
    ));
    assert!(matches!(
        t.capture_agent_used_space_on(20_000, "computer_access_grant"),
        Captured::Invalid(_)
    ));
    assert_eq!(
        t.capture_agent_used_space_on(20_000, "space_bash"),
        Captured::Queued
    );
    assert_eq!(
        t.capture_agent_used_space_on(20_000, "call_tool"),
        Captured::AlreadyRecorded
    );
    let (t2, _) = ready(h.path(), &[]);
    assert_eq!(
        t2.capture_agent_used_space_on(20_000, "upload"),
        Captured::AlreadyRecorded
    );
    assert_eq!(
        t.capture_agent_used_space_on(20_001, "call_tool"),
        Captured::Queued
    );
    t.flush(Duration::from_secs(1));
    let used: Vec<Value> = sink
        .events()
        .into_iter()
        .filter(|e| e["event"] == "cua_agent_used_space")
        .collect();
    assert_eq!(used.len(), 2);
    assert_eq!(used[0]["properties"]["tool_group"], "shell");
    assert_eq!(used[1]["properties"]["tool_group"], "services");

    for env in [
        &[("DO_NOT_TRACK", "1")][..],
        &[("CUA_TELEMETRY", "0")][..],
        &[("CI", "true")][..],
        &[("CUA_AGENT_RUN_ID", "run-1")][..],
    ] {
        let h = tempfile::tempdir().unwrap();
        let (t, sink) = ready(h.path(), env);
        assert_eq!(
            t.capture_agent_used_space_on(20_000, "space_bash"),
            Captured::Disabled,
            "{env:?}"
        );
        t.flush(Duration::from_secs(1));
        assert!(sink.events().is_empty(), "{env:?}");
        assert!(
            !h.path()
                .join("telemetry/funnel/agent_used_space_day")
                .exists()
        );
    }
}

#[test]
fn space_tool_groups_cover_the_tools_that_act_inside_a_space() {
    use events::space_tool_group as g;
    assert_eq!(g("space_bash"), Some("shell"));
    assert_eq!(g("computer_shell"), Some("shell"));
    assert_eq!(g("send_file"), Some("files"));
    assert_eq!(g("computer_file_write"), Some("files"));
    assert_eq!(g("call_tool"), Some("services"));
    assert_eq!(g("agent_start"), Some("agents"));
    assert_eq!(g("computer_screenshot"), Some("computer"));
    assert_eq!(g("teleport_app"), Some("other"));
    for admin in [
        "list_spaces",
        "create_space",
        "delete_space",
        "share_space",
        "computer_access_list",
        "volume_ls",
        "",
    ] {
        assert_eq!(g(admin), None, "{admin}");
    }
}

#[test]
fn a_repeating_persistent_agent_failure_is_sent_once_per_hour() {
    let h = tempfile::tempdir().unwrap();
    let daemon = |home: &Path| {
        let sink = Arc::new(MemorySink::new());
        let t = Telemetry::builder()
            .env(env_of(&[]))
            .home(home)
            .sink(sink.clone())
            .product("daemon", "1.2.3")
            .foreground()
            .build();
        t.acknowledge_notice();
        (t, sink)
    };
    let (t, sink) = daemon(h.path());
    let resume =
        || events::persistent_agent("resume", None, Outcome::Error, Some("other")).unwrap();
    assert_eq!(t.capture(resume()), Captured::Queued);
    assert_eq!(t.capture(resume()), Captured::AlreadyRecorded);
    // Another process of the same install is held back too.
    let (t2, _s2) = daemon(h.path());
    assert_eq!(t2.capture(resume()), Captured::AlreadyRecorded);
    // A different failure, and successes, still go through.
    let pause = events::persistent_agent("pause", None, Outcome::Error, Some("other")).unwrap();
    assert_eq!(t.capture(pause), Captured::Queued);
    let ok = events::persistent_agent("resume", None, Outcome::Ok, None).unwrap();
    assert_eq!(t.capture(ok.clone()), Captured::Queued);
    assert_eq!(t.capture(ok), Captured::Queued);
    t.flush(Duration::from_secs(1));
    let sent = sink
        .events()
        .iter()
        .filter(|e| e["event"] == "cua_persistent_agent")
        .count();
    assert_eq!(sent, 4);
}

#[test]
fn sdk_test_runs_are_marked_synthetic() {
    let synthetic = |product: &str, env: &[(&str, &str)]| {
        let h = tempfile::tempdir().unwrap();
        let t = Telemetry::builder()
            .env(env_of(env))
            .home(h.path())
            .sink(Arc::new(MemorySink::new()))
            .product(product, "1.2.3")
            .foreground()
            .build();
        t.envelope_preview()["is_synthetic"].as_bool().unwrap()
    };
    assert!(synthetic(
        "sdk_python",
        &[("PYTEST_CURRENT_TEST", "t.py::x")]
    ));
    assert!(synthetic("sdk_typescript", &[("VITEST", "true")]));
    assert!(!synthetic("sdk_python", &[]));
    assert!(!synthetic("cli", &[("PYTEST_CURRENT_TEST", "t.py::x")]));
    assert!(synthetic("cli", &[("CUA_TELEMETRY_SYNTHETIC", "1")]));
}

#[test]
fn plan_limit_events_keep_their_vocabulary() {
    let get = |e: &Event, k: &str| e.props[k].as_str().unwrap().to_string();
    let e = events::plan_limit_shown("app_meter", "hours", "team");
    assert_eq!(e.name, "cua_plan_limit_shown");
    assert_eq!(
        (get(&e, "surface"), get(&e, "kind"), get(&e, "plan")),
        ("app_meter".into(), "hours".into(), "teams".into())
    );
    // Caller text never passes: surfaces, kinds and plans coarsen.
    let e = events::plan_limit_shown("/Users/alice", "alice@example.com", "Enterprise");
    assert_eq!(
        (get(&e, "surface"), get(&e, "kind"), get(&e, "plan")),
        ("other".into(), "other".into(), "unknown".into())
    );
    // A limit always names a cap; `none` is only for links not from a limit.
    assert_eq!(
        get(
            &events::plan_limit_shown("cli_limit", "none", "free"),
            "kind"
        ),
        "other"
    );
    let e = events::upgrade_link_opened("app_share", "", "free");
    assert_eq!(e.name, "cua_upgrade_link_opened");
    assert_eq!(get(&e, "kind"), "none");
    assert_eq!(
        get(
            &events::upgrade_link_opened("cli_limit", "sessions", ""),
            "plan"
        ),
        "unknown"
    );
    // Every surface is also a valid `?from=` for the account app.
    for s in schema::PLAN_SURFACES {
        assert!(
            (1..=32).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{s}"
        );
    }
}

/// The fixed provider words are the registry's ids, and a connection event carries nothing else.
#[test]
fn connection_events_use_the_registrys_words_only() {
    let mut registry: Vec<&str> = cua_connections::PROVIDERS.iter().map(|p| p.id).collect();
    registry.push("other");
    registry.sort_unstable();
    let mut ours: Vec<&str> = schema::CONNECTION_PROVIDERS.to_vec();
    ours.sort_unstable();
    assert_eq!(
        ours, registry,
        "regenerate schema::CONNECTION_PROVIDERS from providers/*.toml"
    );
    let mut kinds: Vec<&str> = cua_connections::MethodKind::ALL
        .iter()
        .map(|k| k.word())
        .collect();
    kinds.push("other");
    assert_eq!(schema::CONNECTION_METHODS, kinds.as_slice());
    // A provider, method or action that is not a fixed word is sent as the fallback, never as typed.
    let e = events::connection_changed(
        "http://127.0.0.1:1234/v1",
        "sk-ant-secret",
        "ada@example.com",
        "401 from api.example",
    );
    let text = format!("{e:?}");
    for leak in ["127.0.0.1", "sk-ant", "ada@", "401", "example"] {
        assert!(!text.contains(leak), "{text}");
    }
    let e = events::connection_changed("openrouter", "api_key", "connect", "ok");
    let text = format!("{e:?}");
    assert!(
        text.contains("openrouter") && text.contains("api_key") && text.contains("connect"),
        "{text}"
    );
}

/// The config file may hold an opt-out: when it cannot be read or
/// understood, usage data stays off.
#[test]
fn an_unreadable_opt_out_stays_an_opt_out() {
    for text in [
        "[telemetry]\nenabled = \"off\"\n[default\n",
        "[telemetry]\nenabled = \"nope\"\n",
        "telemetry = \"off\"\n",
        "telemetry = { enabled = false }\n",
    ] {
        let h = tempfile::tempdir().unwrap();
        std::fs::write(h.path().join("config.toml"), text).unwrap();
        sends_nothing(h.path(), &[]);
    }
    // Not valid UTF-8.
    let h = tempfile::tempdir().unwrap();
    std::fs::write(
        h.path().join("config.toml"),
        b"# \xff\n[telemetry]\nenabled = \"off\"\n",
    )
    .unwrap();
    sends_nothing(h.path(), &[]);
    // The switch set to a word it does not know is not a yes.
    let h = tempfile::tempdir().unwrap();
    sends_nothing(h.path(), &[("CUA_TELEMETRY", "never")]);
    let (t, _) = ready(h.path(), &[("CUA_TELEMETRY", " ")]);
    assert!(t.is_enabled(), "empty means not set");
}

/// Writing the switch keeps what else an inline table holds.
#[test]
fn writing_the_switch_keeps_an_inline_table() {
    let h = tempfile::tempdir().unwrap();
    let path = h.path().join("config.toml");
    std::fs::write(&path, "telemetry = { enabled = \"on\", other = 1 }\n").unwrap();
    cua_telemetry::config::write_config_value(h.path(), false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("other = 1"), "{text}");
    assert_eq!(cua_telemetry::config::config_value(h.path()), Some(false));
}

/// Turns telemetry off (in another process) while a send is under way, then
/// fails that send.
struct OffDuringSend {
    config: std::path::PathBuf,
    sends: std::sync::atomic::AtomicUsize,
}

impl Sink for OffDuringSend {
    fn send(&self, _: &Value) -> Result<(), SendError> {
        self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(&self.config, "[telemetry]\nenabled = \"off\"\n").unwrap();
        Err(SendError::Failed("offline".into()))
    }
    fn endpoint(&self) -> String {
        "test".into()
    }
}

/// Off means nothing is sent and nothing is kept for later, also when the
/// switch was flipped while a batch was on its way.
#[test]
fn turning_off_during_a_send_keeps_and_sends_nothing_more() {
    let h = tempfile::tempdir().unwrap();
    let sink = Arc::new(OffDuringSend {
        config: h.path().join("config.toml"),
        sends: Default::default(),
    });
    // A full spool, so the send has more than one batch.
    let (offline, down) = ready(h.path(), &[]);
    down.set_failing(true);
    for _ in 0..80 {
        offline.capture(events::sandbox_deleted("local", Outcome::Ok, None));
        if offline.queued() >= 50 {
            offline.send_once();
        }
    }
    offline.shutdown(Duration::from_secs(1));
    assert!(offline.spooled() > 50);

    let t = Telemetry::builder()
        .env(env_of(&[]))
        .home(h.path())
        .sink(sink.clone())
        .product("cli", "1.2.3")
        .foreground()
        .build();
    assert_eq!(
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None)),
        Captured::Queued
    );
    t.send_once();
    assert_eq!(
        sink.sends.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a batch was sent after the switch was off"
    );
    assert_eq!(t.spooled(), 0, "events were kept after the switch was off");
}

/// The spool is a plain file: what comes back from it passes the same
/// allowlist as a fresh event, or stays on the machine.
#[test]
fn a_changed_spool_never_leaks_through() {
    let h = tempfile::tempdir().unwrap();
    let (t, sink) = ready(h.path(), &[]);
    sink.set_failing(true);
    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t.flush(Duration::from_secs(1));
    let path = h.path().join("telemetry").join("spool.jsonl");
    let good: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut lines: Vec<String> = good.iter().map(Value::to_string).collect();
    type Edit = fn(&mut Value);
    let edits: [Edit; 7] = [
        |v| v["properties"]["path"] = "/Users/alice/leak".into(),
        |v| v["properties"]["outcome"] = "/Users/alice/leak".into(),
        |v| v["distinct_id"] = "alice-leak@example.com".into(),
        |v| v["uuid"] = "leak".into(),
        |v| v["timestamp"] = "9999 leak".into(),
        |v| v["note"] = "leak".into(),
        |v| {
            v["event"] = "$identify".into();
            v["properties"]["$set"] = serde_json::json!({"email": "leak"});
        },
    ];
    for edit in edits {
        let mut v = good.last().unwrap().clone();
        edit(&mut v);
        lines.push(v.to_string());
    }
    std::fs::write(&path, lines.join("\n")).unwrap();

    let (t2, sink2) = ready(h.path(), &[]);
    t2.capture(events::sandbox_deleted("local", Outcome::Ok, None));
    t2.flush(Duration::from_secs(1));
    let sent = sink2.events();
    assert_eq!(sent.len(), good.len() + 1, "{sent:?}");
    assert!(!format!("{sent:?}").contains("leak"));
}

/// Events the sender thread and other threads log or spool at the same time
/// all stay.
#[test]
fn concurrent_captures_lose_no_log_lines() {
    let h = tempfile::tempdir().unwrap();
    let (t, _) = ready(h.path(), &[]);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..10 {
                    t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
                }
            });
        }
    });
    let deleted = t
        .show_last(1000)
        .into_iter()
        .filter(|e| e["payload"]["event"] == "cua_sandbox_deleted")
        .count();
    assert_eq!(deleted, 80);
}

/// A redirect is a failed send: the payload goes to the configured endpoint
/// and nowhere else, and is never counted as delivered.
#[test]
fn a_redirect_is_not_followed() {
    use std::io::{Read, Write};
    let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let to = elsewhere.local_addr().unwrap();
    for status in ["302 Found", "307 Temporary Redirect"] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nlocation: http://{to}/x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        });
        let sink = HttpSink::new(format!("http://{addr}/batch/"), true);
        let sent = sink.send(&serde_json::json!({"batch": []}));
        assert!(matches!(sent, Err(SendError::Failed(_))), "{sent:?}");
        assert!(elsewhere.accept().is_err(), "{status} was followed");
    }
}

/// With stderr a pipe nobody reads (`cua ... 2>&1 | head`), printing the
/// notice must not panic the product call. The child is this same test.
#[test]
fn a_closed_stderr_never_panics_the_caller() {
    const CHILD: &str = "CUA_TELEMETRY_TEST_CLOSED_STDERR";
    if let Some(home) = std::env::var_os(CHILD) {
        let t = client(
            Path::new(&home),
            &[("CUA_TELEMETRY_DEBUG", "1")],
            Arc::new(MemorySink::new()),
        );
        let first = t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
        // Nobody saw the notice, so it is still due and nothing is sent.
        let ok = first == Captured::NoticePending && !t.notice_shown();
        t.acknowledge_notice();
        t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
        std::process::exit(if ok { 42 } else { 43 });
    }
    let h = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_closed_stderr_never_panics_the_caller",
            "--nocapture",
        ])
        .env(CHILD, h.path())
        .stdout(std::process::Stdio::null())
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
}

/// A send that is under way until the test lets it end.
struct HeldSend {
    started: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<Result<(), SendError>>>,
}

impl Sink for HeldSend {
    fn send(&self, _: &Value) -> Result<(), SendError> {
        let _ = self.started.send(());
        self.release.lock().unwrap().recv().unwrap()
    }
    fn endpoint(&self) -> String {
        "test".into()
    }
}

/// A process that exits while a batch is on its way (a slow network) keeps
/// the batch, and what an earlier process left, for the next one. A send
/// that still succeeds takes its events back out, so none is sent twice.
#[test]
fn an_exit_during_a_send_loses_nothing() {
    for (end, kept) in [
        (Err(SendError::Failed("slow".into())), true),
        (Ok(()), false),
        (Err(SendError::Forbidden), false),
    ] {
        let h = tempfile::tempdir().unwrap();
        let (earlier, down) = ready(h.path(), &[]);
        down.set_failing(true);
        earlier.capture(events::app_active());
        earlier.shutdown(Duration::from_secs(1));
        let spooled = earlier.spooled();
        assert!(spooled > 0);

        let (started, on_its_way) = std::sync::mpsc::sync_channel(4);
        let (release, held) = std::sync::mpsc::channel();
        let t = Telemetry::builder()
            .env(env_of(&[]))
            .home(h.path())
            .sink(Arc::new(HeldSend {
                started,
                release: std::sync::Mutex::new(held),
            }))
            .product("cli", "1.2.3")
            .foreground()
            .build();
        assert_eq!(t.capture(events::app_active()), Captured::Queued);
        let sender = {
            let t = t.clone();
            std::thread::spawn(move || t.send_once())
        };
        on_its_way.recv_timeout(Duration::from_secs(10)).unwrap();
        t.shutdown(Duration::ZERO);
        assert_eq!(t.spooled(), spooled + 1, "events on their way were lost");

        release.send(end).unwrap();
        sender.join().unwrap();
        let expect = if kept { spooled + 1 } else { 0 };
        assert_eq!(t.spooled(), expect, "after the send ended");
    }
}
