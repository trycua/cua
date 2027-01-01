//! Registry credentials: env → docker config (`auths` / credential helpers) →
//! anonymous.
//!
//! * `CUA_REGISTRY_USERNAME` + `CUA_REGISTRY_PASSWORD`, for one host only:
//!   `CUA_REGISTRY_HOST`, else `ghcr.io` ([`cua_vmm::registry_auth`], the
//!   rule the container engine's pulls share).
//! * `GITHUB_TOKEN` for `ghcr.io` (user `GITHUB_ACTOR`, else `x-access-token`).
//! * `$DOCKER_CONFIG/config.json` or `~/.docker/config.json`: inline `auths`,
//!   then `credHelpers`/`credsStore` via `docker-credential-<helper> get`
//!   (disable helpers with `CUA_REGISTRY_CRED_HELPERS=0`). Pulls ask the
//!   helper only when the registry refuses anonymous access ([`resolve_quiet`],
//!   then [`resolve_helper`]): Docker Desktop's helper makes macOS ask whether
//!   the app may use "data from other apps", which nobody wants for a public
//!   image.
//! * Private ECR (`<account>.dkr.ecr.<region>.amazonaws.com`, for private
//!   images): `aws ecr get-login-password --region <region>` with
//!   the caller's AWS CLI credentials, when `aws` is installed (disable with
//!   `CUA_REGISTRY_AWS_CLI=0`). Read-only; nothing is written to the docker
//!   config.

use std::path::PathBuf;

use base64::Engine;
pub use cua_vmm::registry_auth::{env_credentials, normalize_registry, registry_of};
use oci_client::secrets::RegistryAuth;

/// Where a credential came from (for logs; never contains the secret).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSource {
    /// Credentials passed with the request (`RegistrySecret`).
    Explicit,
    Env,
    GithubToken,
    DockerConfig,
    CredentialHelper(String),
    AwsCli,
    Anonymous,
}

/// Resolve credentials for `registry` (a host like `ghcr.io`): the whole
/// chain, credential helper included. Pushes use this; pulls start with
/// [`resolve_quiet`].
pub async fn resolve(registry: &str) -> (RegistryAuth, AuthSource) {
    resolve_chain(registry, true).await
}

/// [`resolve`] without the credential helper. Nothing here starts a program
/// that may make macOS ask whether this app can read another app's data
/// (Docker Desktop's helper does), so a pull goes out with what is at hand
/// (or anonymously) and only asks [`resolve_helper`] if the registry refuses.
pub async fn resolve_quiet(registry: &str) -> (RegistryAuth, AuthSource) {
    resolve_chain(registry, false).await
}

/// What the docker credential helper configured for `registry` has for it,
/// `None` when there is none (or `CUA_REGISTRY_CRED_HELPERS=0`). The answer,
/// "nothing" included, is kept for five minutes: one create asks the helper
/// once, not once per request.
pub async fn resolve_helper(registry: &str) -> Option<(RegistryAuth, AuthSource)> {
    helper_credentials(&docker_config()?, registry).await
}

async fn resolve_chain(registry: &str, helpers: bool) -> (RegistryAuth, AuthSource) {
    if let Some(c) = env_credentials(registry) {
        return (RegistryAuth::Basic(c.username, c.password), AuthSource::Env);
    }
    if normalize_registry(registry) == "ghcr.io"
        && let Some(tok) = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
    {
        let user = std::env::var("GITHUB_ACTOR")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "x-access-token".into());
        return (RegistryAuth::Basic(user, tok), AuthSource::GithubToken);
    }
    if let Some(cfg) = docker_config() {
        if let Some((u, p)) = inline_auth(&cfg, registry) {
            return (RegistryAuth::Basic(u, p), AuthSource::DockerConfig);
        }
        if helpers && let Some(found) = helper_credentials(&cfg, registry).await {
            return found;
        }
    }
    if let Some(region) = ecr_region(registry)
        && std::env::var("CUA_REGISTRY_AWS_CLI").as_deref() != Ok("0")
        && let Some(p) = aws_ecr_password(region).await
    {
        return (RegistryAuth::Basic("AWS".into(), p), AuthSource::AwsCli);
    }
    (RegistryAuth::Anonymous, AuthSource::Anonymous)
}

async fn helper_credentials(
    cfg: &serde_json::Value,
    registry: &str,
) -> Option<(RegistryAuth, AuthSource)> {
    if std::env::var("CUA_REGISTRY_CRED_HELPERS").as_deref() == Ok("0") {
        return None;
    }
    let helper = helper_for(cfg, registry)?;
    let (u, p) = helper_login(&helper, helper_server(registry)).await?;
    Some((
        RegistryAuth::Basic(u, p),
        AuthSource::CredentialHelper(helper),
    ))
}

/// [`run_helper`], remembered for five minutes per helper and server.
async fn helper_login(helper: &str, server: &str) -> Option<(String, String)> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    type Login = Option<(String, String)>;
    static CACHE: OnceLock<Mutex<HashMap<String, (Login, Instant)>>> = OnceLock::new();
    let key = format!("{helper}\0{server}");
    let cache = CACHE.get_or_init(Default::default);
    if let Some((login, at)) = cache.lock().ok()?.get(&key)
        && at.elapsed() < Duration::from_secs(300)
    {
        return login.clone();
    }
    let login = run_helper(helper, server).await;
    cache
        .lock()
        .ok()?
        .insert(key, (login.clone(), Instant::now()));
    login
}

fn is_valid_aws_region(region: &str) -> bool {
    !region.is_empty()
        && !region.starts_with('-')
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Region of a private ECR host (`<acct>.dkr.ecr.<region>.amazonaws.com`).
pub fn ecr_region(registry: &str) -> Option<&str> {
    let (account, rest) = registry.split_once(".dkr.ecr.")?;
    if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let region = rest.strip_suffix(".amazonaws.com")?;
    is_valid_aws_region(region).then_some(region)
}

/// A private ECR login token for `region` from the caller's AWS CLI
/// credentials (`aws ecr get-login-password`); the user is `AWS`. `None`
/// when the CLI is missing or refuses.
pub async fn aws_ecr_login(region: &str) -> Option<String> {
    aws_ecr_password(region).await
}

/// ECR tokens last 12 h; reuse one for 6 h per region.
async fn aws_ecr_password(region: &str) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    if !is_valid_aws_region(region) {
        return None;
    }
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, (String, Instant)>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((p, at)) = cache.lock().ok()?.get(region)
        && at.elapsed() < Duration::from_secs(6 * 3600)
    {
        return Some(p.clone());
    }
    let p = aws_ecr_password_uncached(region).await?;
    cache
        .lock()
        .ok()?
        .insert(region.to_string(), (p.clone(), Instant::now()));
    Some(p)
}

async fn aws_ecr_password_uncached(region: &str) -> Option<String> {
    let aws = cua_vmm::host::which("aws")?;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(aws)
            .args(["ecr", "get-login-password", "--region", region])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let p = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !p.is_empty()).then_some(p)
}

fn docker_config() -> Option<serde_json::Value> {
    let dir = std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| cua_vmm::host::home_dir().join(".docker"));
    serde_json::from_slice(&std::fs::read(dir.join("config.json")).ok()?).ok()
}

/// What docker calls Docker Hub wherever it keeps a login: in `auths`, in
/// `credHelpers` and in a credential helper's store.
const DOCKER_HUB: &str = "https://index.docker.io/v1/";

fn is_docker_hub(registry: &str) -> bool {
    normalize_registry(registry) == "docker.io"
}

/// Keys docker uses for a registry in `auths`.
fn auth_keys(registry: &str) -> Vec<String> {
    let mut keys = vec![
        registry.to_string(),
        format!("https://{registry}"),
        format!("https://{registry}/v2/"),
    ];
    if is_docker_hub(registry) {
        keys.push(DOCKER_HUB.into());
    }
    keys
}

/// The name a credential helper has `registry`'s login under. Many helpers
/// (`pass`, `secretservice`) compare it whole, so the host alone finds no
/// Docker Hub login.
fn helper_server(registry: &str) -> &str {
    if is_docker_hub(registry) {
        DOCKER_HUB
    } else {
        registry
    }
}

/// `(username, password)` from `auths.<registry>.auth` (base64 `user:pass`).
pub fn inline_auth(cfg: &serde_json::Value, registry: &str) -> Option<(String, String)> {
    let auths = cfg.get("auths")?.as_object()?;
    for k in auth_keys(registry) {
        let Some(entry) = auths.get(&k) else { continue };
        if let Some(b64) = entry
            .get("auth")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            let s = String::from_utf8(raw).ok()?;
            let (u, p) = s.split_once(':')?;
            return Some((u.to_string(), p.to_string()));
        }
        if let (Some(u), Some(p)) = (
            entry.get("username").and_then(|v| v.as_str()),
            entry.get("password").and_then(|v| v.as_str()),
        ) {
            return Some((u.to_string(), p.to_string()));
        }
    }
    None
}

/// Credential helper configured for `registry` (`credHelpers` wins over `credsStore`).
pub fn helper_for(cfg: &serde_json::Value, registry: &str) -> Option<String> {
    // Docker's own name first, then the host as the config may spell it.
    let names: &[&str] = if is_docker_hub(registry) {
        &[
            DOCKER_HUB,
            "docker.io",
            "index.docker.io",
            "registry-1.docker.io",
        ]
    } else {
        &[registry]
    };
    let helpers = cfg.get("credHelpers");
    if let Some(h) = names.iter().find_map(|name| helpers?.get(name)?.as_str()) {
        return Some(h.to_string());
    }
    cfg.get("credsStore")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn run_helper(helper: &str, server: &str) -> Option<(String, String)> {
    let bin = cua_vmm::host::which(&format!("docker-credential-{helper}"))?;
    let out = cua_vmm::PrefixExec {
        program: bin.display().to_string(),
        prefix: vec![],
    };
    // PrefixExec appends the script as one argument; the helper wants `get`
    // plus the server on stdin.
    let res = cua_vmm::GuestExec::exec(
        &out,
        cua_vmm::ExecRequest::sh("get")
            .stdin(server.as_bytes().to_vec())
            .timeout(std::time::Duration::from_secs(20)),
    )
    .await
    .ok()?;
    if !res.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&res.stdout).ok()?;
    let user = v.get("Username")?.as_str()?.to_string();
    let secret = v.get("Secret")?.as_str()?.to_string();
    Some((user, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_auths_decode_for_all_key_spellings() {
        let cfg = serde_json::json!({
            "auths": {
                "ghcr.io": {"auth": base64::engine::general_purpose::STANDARD.encode("me:tok")},
                "https://index.docker.io/v1/": {"auth": base64::engine::general_purpose::STANDARD.encode("hub:pw")},
                "https://reg.example.com": {"username": "u", "password": "p"}
            }
        });
        assert_eq!(
            inline_auth(&cfg, "ghcr.io"),
            Some(("me".into(), "tok".into()))
        );
        assert_eq!(
            inline_auth(&cfg, "registry-1.docker.io"),
            Some(("hub".into(), "pw".into()))
        );
        assert_eq!(
            inline_auth(&cfg, "reg.example.com"),
            Some(("u".into(), "p".into()))
        );
        assert_eq!(inline_auth(&cfg, "public.ecr.aws"), None);
    }

    #[test]
    fn ecr_hosts_yield_their_region() {
        assert_eq!(
            ecr_region("123456789012.dkr.ecr.us-west-2.amazonaws.com"),
            Some("us-west-2")
        );
        assert_eq!(
            ecr_region("123456789012.dkr.ecr.us-gov-west-1.amazonaws.com"),
            Some("us-gov-west-1")
        );
        for bad in [
            "public.ecr.aws",
            "ghcr.io",
            "12345678901.dkr.ecr.us-west-2.amazonaws.com",
            "1234567890123.dkr.ecr.us-west-2.amazonaws.com",
            "12345678901a.dkr.ecr.us-west-2.amazonaws.com",
            "evil.123456789012.dkr.ecr.us-west-2.amazonaws.com",
            ".dkr.ecr.us-west-2.amazonaws.com",
            "123456789012.dkr.ecr.-us-west-2.amazonaws.com",
            "123456789012.dkr.ecr.--endpoint-url.amazonaws.com",
            "123456789012.dkr.ecr.US-WEST-2.amazonaws.com",
            "123456789012.dkr.ecr.us_west_2.amazonaws.com",
            "123456789012.dkr.ecr.us-west-2.evil.amazonaws.com",
            "123456789012.dkr.ecr..amazonaws.com",
            "123456789012.dkr.ecr.us-west-2.amazonaws.com:5000",
        ] {
            assert_eq!(ecr_region(bad), None, "{bad}");
        }
    }

    #[test]
    fn helper_selection_prefers_per_registry() {
        let cfg = serde_json::json!({"credsStore": "desktop", "credHelpers": {"123.dkr.ecr.us-east-1.amazonaws.com": "ecr-login"}});
        assert_eq!(
            helper_for(&cfg, "123.dkr.ecr.us-east-1.amazonaws.com").as_deref(),
            Some("ecr-login")
        );
        assert_eq!(helper_for(&cfg, "ghcr.io").as_deref(), Some("desktop"));
        assert_eq!(helper_server("ghcr.io"), "ghcr.io");
        assert_eq!(
            helper_for(&serde_json::json!({"credsStore": ""}), "x"),
            None
        );
    }
}
