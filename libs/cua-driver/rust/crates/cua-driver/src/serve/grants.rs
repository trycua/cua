// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live authorization grants: a daemon in standard mode confirms each one
//! with a single-use challenge before it takes effect.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_driver_core::authorization::{self, GrantScope, PermissionMode};
#[cfg(target_os = "macos")]
use platform_macos::grant_prompt::{LocalAuthAvailability, LocalAuthOutcome};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::DaemonResponse;
use crate::sdk_adapter::SdkAdapter;

const GRANT_CHALLENGE_TTL: Duration = Duration::from_secs(60);
const MAX_PENDING_GRANT_CHALLENGES: usize = 16;
const GRANT_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const GRANT_CODE_LEN: usize = 8;
#[cfg(all(target_os = "macos", not(test)))]
const LOCAL_AUTH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantChallengeArgs {
    grant: String,
    browsers: Option<Vec<String>>,
    ttl: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantAuthorizationArgs {
    grant: String,
    browsers: Option<Vec<String>>,
    ttl: Option<String>,
    challenge_id: Option<String>,
    confirmation_code: Option<String>,
}

#[derive(Debug, Clone)]
enum GrantChallengeKind {
    #[cfg(target_os = "macos")]
    LocalAuthentication,
    TtyCode(String),
}

/// What a client asked to grant. A confirmation must name the same target as
/// the challenge it answers.
#[derive(Debug, Clone, PartialEq)]
struct GrantTarget {
    grant: &'static str,
    scope: GrantScope,
    ttl: Option<Duration>,
}

impl GrantTarget {
    fn parse(
        grant: &str,
        browsers: Option<&[String]>,
        ttl: Option<&str>,
    ) -> Result<Self, DaemonResponse> {
        let parse = || {
            Ok(Self {
                grant: authorization::normalize_launch_grant(grant)?,
                scope: crate::grant::parse_grant_scope(browsers)?,
                ttl: ttl.map(authorization::parse_grant_ttl).transpose()?,
            })
        };
        parse().map_err(|error: String| DaemonResponse::err(error, 64))
    }
}

#[derive(Debug, Clone)]
struct PendingGrantChallenge {
    target: GrantTarget,
    kind: GrantChallengeKind,
    expires_at: Instant,
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestLocalAuthMode {
    Unavailable,
    CheckDenied,
    Approve,
    Deny,
    EvaluateUnavailable,
}

struct GrantCoordinatorInner {
    challenges: Mutex<HashMap<String, PendingGrantChallenge>>,
    confirm_lock: Mutex<()>,
    #[cfg(all(test, target_os = "macos"))]
    test_local_auth: TestLocalAuthMode,
}

#[derive(Clone)]
pub(super) struct GrantCoordinator(Arc<GrantCoordinatorInner>);

fn random_bytes<const N: usize>() -> Result<[u8; N], DaemonResponse> {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0_u8; N];
    SystemRandom::new().fill(&mut bytes).map_err(|_| {
        DaemonResponse::err("failed to gather random bytes for grant challenge", 70)
    })?;
    Ok(bytes)
}

fn new_grant_confirmation_code() -> Result<String, DaemonResponse> {
    // 32-char alphabet divides 256 evenly (no modulo bias).
    let bytes = random_bytes::<GRANT_CODE_LEN>()?;
    Ok(bytes
        .into_iter()
        .map(|byte| GRANT_CODE_ALPHABET[(byte as usize) % GRANT_CODE_ALPHABET.len()] as char)
        .collect())
}

fn confirmation_codes_match(expected: &str, supplied: &str) -> bool {
    constant_time_equal(expected, &supplied.trim().to_ascii_uppercase())
}

fn constant_time_equal(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or_default();
        let b = right.get(index).copied().unwrap_or_default();
        difference |= usize::from(std::hint::black_box(a ^ b));
    }
    difference == 0
}

pub(super) fn check_grant_ipc_allowed(
    mode: Result<PermissionMode, String>,
    embedded: bool,
    trusted_host_connection: bool,
    fresh: bool,
) -> Result<(), DaemonResponse> {
    let refusal = if !fresh {
        "live grant management requires a fresh daemon connection without an active session"
            .to_owned()
    } else if embedded && !trusted_host_connection {
        "live grant management in embedded mode requires the authenticated host connection"
            .to_owned()
    } else {
        match mode {
            Ok(PermissionMode::Standard) => return Ok(()),
            Ok(other) => format!(
                "live grant management is allowed only in standard permission mode (current mode: {})",
                other.as_str()
            ),
            Err(error) => format!("permission mode is unavailable: {error}"),
        }
    };
    Err(DaemonResponse::err(refusal, 77))
}

/// Answer `revoke_authorization`: end one session, one grant, or everything.
pub(super) async fn revoke(sdk: &SdkAdapter, args: &Value) -> Result<Value, String> {
    let named = |key: &str| args[key].as_str().filter(|value| !value.is_empty());
    let all = args["all"].as_bool().unwrap_or(false);
    let browsers = &args["browsers"];
    match (all, named("session"), named("grant")) {
        (true, None, None) if !browsers.is_null() => {
            Err("revoke_authorization does not accept browsers with all=true".to_owned())
        }
        (true, None, None) => Ok(json!({
            "revoked": sdk.revoke_all_sessions().await,
            "revoked_grants": authorization::revoke_all_grants(),
            "scope": "all",
        })),
        (false, Some(_), None) if !browsers.is_null() => {
            Err("revoke_authorization does not accept browsers with session".to_owned())
        }
        (false, Some(session), None) => {
            sdk.end_session(session).await?;
            Ok(json!({"revoked": 1, "scope": "session"}))
        }
        (false, None, Some(grant)) => {
            let browsers = match browsers {
                Value::Null => None,
                Value::Array(items) => Some(
                    items
                        .iter()
                        .map(|item| item.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()
                        .ok_or("browsers entries must be strings")?,
                ),
                _ => return Err("browsers must be an array of browser names".to_owned()),
            };
            let grant = authorization::normalize_launch_grant(grant)?;
            let products = crate::grant::parse_revoke_browsers(browsers.as_deref())?;
            Ok(json!({
                "revoked": authorization::revoke_grant(grant, products.as_ref())?,
                "grant": grant,
                "scope": if products.is_some() { "products" } else { "grant" },
                "active_grants": authorization::active_grants(),
            }))
        }
        _ => Err(
            "revoke_authorization requires exactly one of session, grant, or all=true".to_owned(),
        ),
    }
}

impl GrantCoordinator {
    pub(super) fn new() -> Self {
        Self(Arc::new(GrantCoordinatorInner {
            challenges: Mutex::default(),
            confirm_lock: Mutex::default(),
            #[cfg(all(test, target_os = "macos"))]
            test_local_auth: TestLocalAuthMode::Unavailable,
        }))
    }

    #[cfg(all(test, target_os = "macos"))]
    fn with_test_local_auth(test_local_auth: TestLocalAuthMode) -> Self {
        Self(Arc::new(GrantCoordinatorInner {
            challenges: Mutex::default(),
            confirm_lock: Mutex::default(),
            test_local_auth,
        }))
    }

    #[cfg(all(test, target_os = "macos"))]
    async fn can_use_local_auth(&self) -> LocalAuthAvailability {
        match self.0.test_local_auth {
            TestLocalAuthMode::Unavailable => {
                LocalAuthAvailability::Unavailable("test local auth disabled".to_owned())
            }
            TestLocalAuthMode::CheckDenied => {
                LocalAuthAvailability::Denied("biometry locked out".to_owned())
            }
            TestLocalAuthMode::Approve
            | TestLocalAuthMode::Deny
            | TestLocalAuthMode::EvaluateUnavailable => LocalAuthAvailability::Available,
        }
    }

    #[cfg(all(not(test), target_os = "macos"))]
    async fn can_use_local_auth(&self) -> LocalAuthAvailability {
        tokio::task::spawn_blocking(platform_macos::grant_prompt::can_authenticate)
            .await
            .unwrap_or_else(|error| {
                LocalAuthAvailability::Denied(format!("local auth check task failed: {error}"))
            })
    }

    #[cfg(all(test, target_os = "macos"))]
    async fn run_local_auth(&self, _reason: String) -> LocalAuthOutcome {
        match self.0.test_local_auth {
            TestLocalAuthMode::Approve => LocalAuthOutcome::Approved,
            TestLocalAuthMode::Deny | TestLocalAuthMode::CheckDenied => {
                LocalAuthOutcome::Denied("user declined".to_owned())
            }
            TestLocalAuthMode::Unavailable | TestLocalAuthMode::EvaluateUnavailable => {
                LocalAuthOutcome::Unavailable("not interactive".to_owned())
            }
        }
    }

    #[cfg(all(not(test), target_os = "macos"))]
    async fn run_local_auth(&self, reason: String) -> LocalAuthOutcome {
        tokio::task::spawn_blocking(move || {
            platform_macos::grant_prompt::evaluate(&reason, LOCAL_AUTH_TIMEOUT)
        })
        .await
        .unwrap_or_else(|error| {
            LocalAuthOutcome::Denied(format!("local auth task failed: {error}"))
        })
    }

    async fn insert_challenge(
        &self,
        target: GrantTarget,
        kind: GrantChallengeKind,
    ) -> Result<String, DaemonResponse> {
        let now = Instant::now();
        let id = format!("gc-{:032x}", u128::from_be_bytes(random_bytes()?));
        let mut challenges = self.0.challenges.lock().await;
        challenges.retain(|_, candidate| candidate.expires_at > now);
        if challenges.len() >= MAX_PENDING_GRANT_CHALLENGES {
            return Err(DaemonResponse::err(
                "too many pending grant confirmation challenges; try again shortly",
                75,
            ));
        }
        let challenge = PendingGrantChallenge {
            target,
            kind,
            expires_at: now + GRANT_CHALLENGE_TTL,
        };
        challenges.insert(id.clone(), challenge);
        Ok(id)
    }

    async fn take_challenge(&self, id: &str) -> Result<PendingGrantChallenge, DaemonResponse> {
        // Remove before validation so every presented challenge is single use,
        // including expired, replayed, or scope-mismatched attempts.
        let now = Instant::now();
        let mut challenges = self.0.challenges.lock().await;
        let challenge = challenges.remove(id);
        challenges.retain(|_, candidate| candidate.expires_at > now);
        match challenge {
            Some(challenge) if now < challenge.expires_at => Ok(challenge),
            Some(_) => Err("grant confirmation challenge expired"),
            None => Err("grant confirmation challenge is missing, expired, or already used"),
        }
        .map_err(|error| DaemonResponse::err(error, 77))
    }

    async fn issue_tty_challenge(
        &self,
        target: GrantTarget,
    ) -> Result<(String, String), DaemonResponse> {
        let code = new_grant_confirmation_code()?;
        let kind = GrantChallengeKind::TtyCode(code.clone());
        Ok((self.insert_challenge(target, kind).await?, code))
    }

    pub(super) async fn challenge(&self, args: Value) -> Result<Value, DaemonResponse> {
        let args: GrantChallengeArgs = serde_json::from_value(args).map_err(|error| {
            DaemonResponse::err(format!("invalid grant_challenge request: {error}"), 64)
        })?;
        let target =
            GrantTarget::parse(&args.grant, args.browsers.as_deref(), args.ttl.as_deref())?;
        if self.0.confirm_lock.try_lock().is_err() {
            return Err(confirmation_in_progress());
        }
        let mut issued = json!({
            "expires_in_seconds": GRANT_CHALLENGE_TTL.as_secs(),
            "scope": crate::grant::format_scope(&target.scope),
            "ttl_seconds": target.ttl.map(|ttl| ttl.as_secs()),
        });

        #[cfg(target_os = "macos")]
        match self.can_use_local_auth().await {
            LocalAuthAvailability::Available => {
                let kind = GrantChallengeKind::LocalAuthentication;
                issued["method"] = json!("local_authentication");
                issued["challenge_id"] = json!(self.insert_challenge(target, kind).await?);
                return Ok(issued);
            }
            LocalAuthAvailability::Denied(reason) => return Err(confirmation_denied(&reason)),
            LocalAuthAvailability::Unavailable(_) => {}
        }

        let (challenge_id, code) = self.issue_tty_challenge(target).await?;
        issued["method"] = json!("tty_code");
        issued["challenge_id"] = json!(challenge_id);
        issued["code"] = json!(code);
        Ok(issued)
    }

    pub(super) async fn authorize(&self, args: Value) -> Result<Value, DaemonResponse> {
        let refuse = |reason: &str| Err(DaemonResponse::err(reason, 77));
        let args: GrantAuthorizationArgs = serde_json::from_value(args).map_err(|error| {
            DaemonResponse::err(format!("invalid grant_authorization request: {error}"), 64)
        })?;
        let target =
            GrantTarget::parse(&args.grant, args.browsers.as_deref(), args.ttl.as_deref())?;
        let Some(challenge_id) = args.challenge_id.as_deref().filter(|id| !id.is_empty()) else {
            return refuse("grant confirmation challenge is required");
        };
        let Ok(_confirm_guard) = self.0.confirm_lock.try_lock() else {
            return Err(confirmation_in_progress());
        };
        let challenge = self.take_challenge(challenge_id).await?;
        if challenge.target != target {
            return refuse(
                "grant confirmation challenge does not match requested grant, scope, or TTL",
            );
        }

        match challenge.kind {
            #[cfg(target_os = "macos")]
            GrantChallengeKind::LocalAuthentication => {
                let reason =
                    crate::grant::format_local_auth_reason(target.grant, &target.scope, target.ttl);
                match self.run_local_auth(reason).await {
                    LocalAuthOutcome::Approved => {}
                    LocalAuthOutcome::Denied(reason) => return Err(confirmation_denied(&reason)),
                    LocalAuthOutcome::Unavailable(reason) => {
                        let (challenge_id, code) = self.issue_tty_challenge(target).await?;
                        return Ok(json!({
                            "status": "challenge_required",
                            "method": "tty_code",
                            "challenge_id": challenge_id,
                            "code": code,
                            "expires_in_seconds": GRANT_CHALLENGE_TTL.as_secs(),
                            "reason": reason,
                        }));
                    }
                }
            }
            GrantChallengeKind::TtyCode(expected) => match args.confirmation_code.as_deref() {
                None => return refuse("grant confirmation code is required"),
                Some(supplied) if !confirmation_codes_match(&expected, supplied) => {
                    return refuse("grant confirmation code did not match");
                }
                Some(_) => {}
            },
        }

        let status =
            authorization::grant_live_authorization(target.grant, target.scope, target.ttl)
                .map_err(|error| DaemonResponse::err(error, 64))?;
        Ok(json!({"status": "granted", "grant": status}))
    }
}

fn confirmation_in_progress() -> DaemonResponse {
    DaemonResponse::err("another grant confirmation is already in progress", 75)
}

#[cfg(target_os = "macos")]
fn confirmation_denied(reason: &str) -> DaemonResponse {
    DaemonResponse::err(format!("grant confirmation denied: {reason}"), 77)
}

#[cfg(test)]
mod grant_ipc_policy_tests {
    use super::check_grant_ipc_allowed;
    use cua_driver_core::authorization::PermissionMode;

    #[test]
    fn grant_ipc_policy_gate_rejects_wrong_mode_embedded_non_host_and_non_fresh() {
        assert!(check_grant_ipc_allowed(Ok(PermissionMode::Standard), false, false, true).is_ok());
        assert!(check_grant_ipc_allowed(Ok(PermissionMode::Standard), true, true, true).is_ok());
        for (mode, embedded, trusted, fresh) in [
            (Ok(PermissionMode::Bounded), false, false, true),
            (Ok(PermissionMode::Unrestricted), false, false, true),
            (Err("bad mode".to_owned()), false, false, true),
            (Ok(PermissionMode::Standard), true, false, true),
            (Ok(PermissionMode::Standard), false, false, false),
            (Ok(PermissionMode::Standard), true, true, false),
        ] {
            let err = check_grant_ipc_allowed(mode, embedded, trusted, fresh).unwrap_err();
            assert!(!err.ok);
            assert_eq!(err.exit_code, Some(77), "{err:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod grant_ipc_tests {
    use super::{
        DaemonResponse, GrantChallengeKind, GrantCoordinator, GrantTarget, PendingGrantChallenge,
    };
    use crate::serve::connection::Service;
    use crate::serve::listener::Client;
    use crate::serve::DaemonRequest;
    use cua_driver_core::authorization::GrantScope;
    use cua_driver_core::browser::BrowserProduct;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct ClearGrants;
    impl Drop for ClearGrants {
        fn drop(&mut self) {
            let _ = cua_driver_core::authorization::revoke_all_grants();
        }
    }

    fn req(method: &str, name: Option<&str>, args: Option<serde_json::Value>) -> DaemonRequest {
        DaemonRequest {
            name: name.map(str::to_owned),
            args,
            ..DaemonRequest::new(method)
        }
    }

    async fn exchange(
        client: &mut BufReader<tokio::net::UnixStream>,
        request: &DaemonRequest,
    ) -> DaemonResponse {
        let mut line = serde_json::to_vec(request).unwrap();
        line.push(b'\n');
        client.get_mut().write_all(&line).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let mut reply = String::new();
        let n = client.read_line(&mut reply).await.unwrap();
        assert!(n > 0, "daemon closed connection unexpectedly");
        serde_json::from_str(&reply).unwrap()
    }

    fn spawn_conn(
        sdk: Arc<crate::sdk_adapter::SdkAdapter>,
        trusted_host: bool,
        coordinator: GrantCoordinator,
    ) -> (
        BufReader<tokio::net::UnixStream>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (reader, writer) = server.into_split();
        let (mut service, _shutdown) = Service::new(sdk);
        service.grants = coordinator;
        let handle = tokio::spawn(service.serve(Client {
            reader,
            writer,
            is_embedded_host: trusted_host,
        }));
        (BufReader::new(client), handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grant_ipc_challenge_and_revocation_security_boundary() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let _clear = ClearGrants;
        let _ = cua_driver_core::authorization::revoke_all_grants();

        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let coordinator = GrantCoordinator::new();
        let (mut client, handle) = spawn_conn(sdk.clone(), false, coordinator.clone());

        // 1. Missing challenge is refused with exit 77.
        let missing = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await;
        assert!(!missing.ok);
        assert_eq!(missing.exit_code, Some(77), "{missing:?}");

        // 2. Forged `confirmed: true` is rejected.
        let forged = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({"grant": "existing-profile", "confirmed": true})),
            ),
        )
        .await;
        assert!(!forged.ok, "{forged:?}");
        assert!(!cua_driver_core::authorization::has_any_active_grant(
            "existing_profile"
        ));

        // 3. Wrong code is refused and burns the single-use challenge so replay fails.
        let ch = exchange(
            &mut client,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["chrome"], "ttl": "30m"})),
            ),
        )
        .await;
        assert!(ch.ok, "{ch:?}");
        let ch_val = ch.result.unwrap();
        assert_eq!(ch_val["method"], "tty_code");
        let ch_id = ch_val["challenge_id"].as_str().unwrap().to_owned();
        let code = ch_val["code"].as_str().unwrap().to_owned();
        assert_eq!(code.len(), super::GRANT_CODE_LEN);

        let wrong = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["chrome"],
                    "ttl": "30m",
                    "challenge_id": ch_id,
                    "confirmation_code": "WRONG999",
                })),
            ),
        )
        .await;
        assert!(!wrong.ok);
        assert_eq!(wrong.exit_code, Some(77), "{wrong:?}");

        let replay = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["chrome"],
                    "ttl": "30m",
                    "challenge_id": ch_id,
                    "confirmation_code": code,
                })),
            ),
        )
        .await;
        assert!(!replay.ok);
        assert_eq!(replay.exit_code, Some(77), "{replay:?}");

        // 4. Scope mismatch is refused and burns the challenge.
        let ch = exchange(
            &mut client,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["chrome"]})),
            ),
        )
        .await
        .result
        .unwrap();
        let mismatch = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["edge"],
                    "challenge_id": ch["challenge_id"],
                    "confirmation_code": ch["code"],
                })),
            ),
        )
        .await;
        assert!(!mismatch.ok);
        assert_eq!(mismatch.exit_code, Some(77), "{mismatch:?}");

        // 5. Expired challenge is refused.
        coordinator.0.challenges.lock().await.insert(
            "gc-expired".to_owned(),
            PendingGrantChallenge {
                target: GrantTarget {
                    grant: "existing_profile",
                    scope: GrantScope::All,
                    ttl: None,
                },
                kind: GrantChallengeKind::TtyCode("ABCDEFGH".to_owned()),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        let expired = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "challenge_id": "gc-expired",
                    "confirmation_code": "ABCDEFGH",
                })),
            ),
        )
        .await;
        assert!(!expired.ok);
        assert_eq!(expired.exit_code, Some(77), "{expired:?}");

        // 6. Concurrent confirmation attempts are serialized (exit 75 when busy).
        {
            let _held = coordinator.0.confirm_lock.lock().await;
            let busy = exchange(
                &mut client,
                &req(
                    "grant_challenge",
                    None,
                    Some(json!({"grant": "existing-profile"})),
                ),
            )
            .await;
            assert!(!busy.ok);
            assert_eq!(busy.exit_code, Some(75), "{busy:?}");
        }

        // 7. Valid scoped grant succeeds and hides from legacy launch_grants.
        let ch = exchange(
            &mut client,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["chrome", "edge"]})),
            ),
        )
        .await
        .result
        .unwrap();
        let granted = exchange(
            &mut client,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["chrome", "edge"],
                    "challenge_id": ch["challenge_id"],
                    "confirmation_code": ch["code"].as_str().unwrap().to_ascii_lowercase(),
                })),
            ),
        )
        .await;
        assert!(granted.ok, "{granted:?}");
        assert_eq!(granted.result.unwrap()["status"], "granted");

        let status = exchange(&mut client, &req("authorization_status", None, None))
            .await
            .result
            .unwrap();
        assert_eq!(status["launch_grants"], json!([]));
        assert_eq!(
            status["active_grants"][0]["products"],
            json!(["chrome", "edge"])
        );

        // 8. Scoped revoke removes only Chrome.
        let rev_chrome = exchange(
            &mut client,
            &req(
                "revoke_authorization",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["chrome"]})),
            ),
        )
        .await;
        assert!(rev_chrome.ok, "{rev_chrome:?}");
        assert_eq!(rev_chrome.result.unwrap()["revoked"], 1);
        assert!(!cua_driver_core::authorization::grant_covers_product(
            "existing_profile",
            Some(BrowserProduct::GoogleChrome)
        ));
        assert!(cua_driver_core::authorization::grant_covers_product(
            "existing_profile",
            Some(BrowserProduct::MicrosoftEdge)
        ));

        // 9. Grant `all`, reject single-browser revoke, then `revoke_authorization {all: true}`.
        let ch = exchange(
            &mut client,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await
        .result
        .unwrap();
        assert!(
            exchange(
                &mut client,
                &req(
                    "grant_authorization",
                    None,
                    Some(json!({
                        "grant": "existing-profile",
                        "challenge_id": ch["challenge_id"],
                        "confirmation_code": ch["code"],
                    })),
                ),
            )
            .await
            .ok
        );
        let bad_rev = exchange(
            &mut client,
            &req(
                "revoke_authorization",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["edge"]})),
            ),
        )
        .await;
        assert!(!bad_rev.ok);
        assert_eq!(bad_rev.exit_code, Some(64), "{bad_rev:?}");

        // 10. MCP `call` cannot reach grant RPC methods.
        for tool in ["grant", "grant_challenge", "grant_authorization"] {
            let called = exchange(&mut client, &req("call", Some(tool), Some(json!({})))).await;
            assert!(!called.ok, "{tool} must not be callable as a tool");
            assert_eq!(called.exit_code, Some(64), "{tool}: {called:?}");
        }

        // 11. Connection that already bound a session is refused (not fresh).
        let mut begin = req("session_begin", None, None);
        begin.session_id = Some("bound-sess".to_owned());
        assert!(exchange(&mut client, &begin).await.ok);
        let non_fresh = exchange(
            &mut client,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await;
        assert!(!non_fresh.ok);
        assert_eq!(non_fresh.exit_code, Some(77), "{non_fresh:?}");

        // 12. `revoke_authorization {all: true}` clears both sessions and grants.
        let rev_all = exchange(
            &mut client,
            &req("revoke_authorization", None, Some(json!({"all": true}))),
        )
        .await;
        assert!(rev_all.ok, "{rev_all:?}");
        let rev_val = rev_all.result.unwrap();
        assert!(rev_val["revoked"].is_u64());
        assert_eq!(rev_val["revoked_grants"], 1);
        assert!(!cua_driver_core::authorization::has_any_active_grant(
            "existing_profile"
        ));

        drop(client);
        let _ = handle.await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn macos_local_auth_approve_deny_and_tty_fallback() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let _clear = ClearGrants;
        let _ = cua_driver_core::authorization::revoke_all_grants();
        let (_driver, sdk, _calls) = crate::probe_sdk().await;

        // CheckDenied -> fail closed with exit 77 on challenge instead of falling back to tty_code
        let denied_check_coord =
            GrantCoordinator::with_test_local_auth(super::TestLocalAuthMode::CheckDenied);
        let (mut c, h) = spawn_conn(sdk.clone(), false, denied_check_coord);
        let ch_denied = exchange(
            &mut c,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await;
        assert!(!ch_denied.ok, "{ch_denied:?}");
        assert_eq!(ch_denied.exit_code, Some(77));
        assert!(ch_denied.result.is_none());
        assert!(!cua_driver_core::authorization::has_any_active_grant(
            "existing_profile"
        ));
        drop(c);
        let _ = h.await;

        // Deny
        let deny_coord = GrantCoordinator::with_test_local_auth(super::TestLocalAuthMode::Deny);
        let (mut c, h) = spawn_conn(sdk.clone(), false, deny_coord);
        let ch = exchange(
            &mut c,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await
        .result
        .unwrap();
        assert_eq!(ch["method"], "local_authentication");
        let denied = exchange(
            &mut c,
            &req(
                "grant_authorization",
                None,
                Some(json!({"grant": "existing-profile", "challenge_id": ch["challenge_id"]})),
            ),
        )
        .await;
        assert!(!denied.ok);
        assert_eq!(denied.exit_code, Some(77));
        assert!(!cua_driver_core::authorization::has_any_active_grant(
            "existing_profile"
        ));
        drop(c);
        let _ = h.await;

        // Approve
        let ok_coord = GrantCoordinator::with_test_local_auth(super::TestLocalAuthMode::Approve);
        let (mut c, h) = spawn_conn(sdk.clone(), false, ok_coord);
        let ch = exchange(
            &mut c,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile"})),
            ),
        )
        .await
        .result
        .unwrap();
        assert_eq!(ch["method"], "local_authentication");
        let ok = exchange(
            &mut c,
            &req(
                "grant_authorization",
                None,
                Some(json!({"grant": "existing-profile", "challenge_id": ch["challenge_id"]})),
            ),
        )
        .await;
        assert!(ok.ok, "{ok:?}");
        assert!(cua_driver_core::authorization::launch_grant_enabled(
            "existing_profile"
        ));
        let _ = cua_driver_core::authorization::revoke_all_grants();
        drop(c);
        let _ = h.await;

        // EvaluateUnavailable -> falls back to daemon-issued tty_code challenge (never silent-allow)
        let fb_coord =
            GrantCoordinator::with_test_local_auth(super::TestLocalAuthMode::EvaluateUnavailable);
        let (mut c, h) = spawn_conn(sdk, false, fb_coord);
        let ch = exchange(
            &mut c,
            &req(
                "grant_challenge",
                None,
                Some(json!({"grant": "existing-profile", "browsers": ["brave"]})),
            ),
        )
        .await
        .result
        .unwrap();
        let fallback = exchange(
            &mut c,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["brave"],
                    "challenge_id": ch["challenge_id"],
                })),
            ),
        )
        .await
        .result
        .unwrap();
        assert_eq!(fallback["status"], "challenge_required");
        assert_eq!(fallback["method"], "tty_code");
        assert!(!cua_driver_core::authorization::has_any_active_grant(
            "existing_profile"
        ));
        let completed = exchange(
            &mut c,
            &req(
                "grant_authorization",
                None,
                Some(json!({
                    "grant": "existing-profile",
                    "browsers": ["brave"],
                    "challenge_id": fallback["challenge_id"],
                    "confirmation_code": fallback["code"],
                })),
            ),
        )
        .await;
        assert!(completed.ok, "{completed:?}");
        assert!(cua_driver_core::authorization::grant_covers_product(
            "existing_profile",
            Some(BrowserProduct::Brave)
        ));
        drop(c);
        let _ = h.await;
    }
}
