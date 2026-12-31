//! What every contrib provider shares: credentials (environment first,
//! then `cua auth provider set`), a JSON API client that never logs
//! secrets, template cache keys and bounded polling.

use cua_sandbox_core::{Error, ProviderImage, Result};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Write as _,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime},
};

/// A secret string: `Debug` and `Display` never show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a value.
    pub fn new(v: impl Into<String>) -> Self {
        Self(v.into())
    }

    /// The value (only for building request headers).
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Where `cua auth provider set` keeps provider keys:
/// `$CUA_HOME/contrib/credentials.json` (owner-only), `{provider: {VAR: value}}`.
#[derive(Clone, Debug)]
pub struct CredentialStore {
    path: PathBuf,
}

impl Default for CredentialStore {
    fn default() -> Self {
        Self::at(
            cua_auth::cua_home()
                .join("contrib")
                .join("credentials.json"),
        )
    }
}

/// How long a change waits for another one, which only reads and writes a
/// small file.
const LOCK_WAIT: Duration = Duration::from_secs(10);

type StoreMap = BTreeMap<String, BTreeMap<String, String>>;

impl CredentialStore {
    /// A store at `path` (tests).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn read(&self) -> StoreMap {
        self.load().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read the stored provider credentials");
            StoreMap::new()
        })
    }

    /// Held from reading the store to replacing it, so a change another
    /// process (or thread) makes meanwhile is not lost. The lock is a file
    /// beside the store, as the store itself is replaced; it is released when
    /// the returned handle is dropped, or the process ends.
    fn lock(&self) -> Result<std::fs::File> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        let f = opts.open(PathBuf::from(name))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(Error::Timeout(format!(
                        "{} is in use by another cua process; try again",
                        self.path.display()
                    )));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// What is stored (nothing when there is no file). A file that is there
    /// but cannot be read is an error, so a change never replaces the other
    /// providers' keys with nothing.
    fn load(&self) -> Result<StoreMap> {
        let b = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StoreMap::new()),
            Err(e) => return Err(e.into()),
        };
        // Only where it broke: the message of a parse error can quote a key.
        serde_json::from_slice(&b).map_err(|e| {
            Error::InvalidArgument(format!(
                "{} is damaged (line {}, column {}); fix it or move it away, then try again",
                self.path.display(),
                e.line(),
                e.column()
            ))
        })
    }

    fn write(&self, m: &StoreMap) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = serde_json::to_vec_pretty(m)?;
        let (tmp, mut f) = create_private_beside(&self.path)?;
        let written = f.write_all(&body).and_then(|()| f.sync_all());
        drop(f);
        let done = written.and_then(|()| std::fs::rename(&tmp, &self.path));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(done?)
    }

    /// The stored value of `var` for `provider`.
    pub fn get(&self, provider: &str, var: &str) -> Option<Secret> {
        self.read()
            .get(provider)
            .and_then(|m| m.get(var))
            .filter(|v| !v.is_empty())
            .map(|v| Secret::new(v.clone()))
    }

    /// Stores `var` for `provider`.
    pub fn set(&self, provider: &str, var: &str, value: &Secret) -> Result<()> {
        let _held = self.lock()?;
        let mut m = self.load()?;
        m.entry(provider.to_string())
            .or_default()
            .insert(var.to_string(), value.expose().to_string());
        self.write(&m)
    }

    /// Removes everything stored for `provider`; whether anything was.
    pub fn remove(&self, provider: &str) -> Result<bool> {
        let _held = self.lock()?;
        let mut m = self.load()?;
        let had = m.remove(provider).is_some();
        if had {
            self.write(&m)?;
        }
        Ok(had)
    }

    /// The variable names stored per provider (never the values).
    pub fn names(&self) -> BTreeMap<String, Vec<String>> {
        self.read()
            .into_iter()
            .map(|(p, m)| (p, m.into_keys().collect()))
            .collect()
    }
}

/// A new file beside `path` that only the owner can read from the moment it
/// exists. It is never one that was already there, nor a link's target.
fn create_private_beside(path: &std::path::Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!(
        "{}-{nanos:x}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let f = opts.open(&tmp)?;
    Ok((tmp, f))
}

/// Where a credential came from (for `cua auth provider ls`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    /// An environment variable.
    Env,
    /// `cua auth provider set`.
    Store,
}

/// The first of `vars` set in the environment, else in `store`, with the
/// variable it came from.
pub fn credential<'v>(
    store: &CredentialStore,
    provider: &str,
    vars: &[&'v str],
) -> Option<(Secret, &'v str, CredentialSource)> {
    for v in vars {
        if let Ok(value) = std::env::var(v)
            && !value.trim().is_empty()
        {
            return Some((Secret::new(value.trim()), *v, CredentialSource::Env));
        }
    }
    for v in vars {
        if let Some(s) = store.get(provider, v) {
            return Some((s, *v, CredentialSource::Store));
        }
    }
    None
}

/// [`Error::ContribNotConfigured`] naming how to configure `provider`.
pub fn not_configured(provider: &str, vars: &[&str]) -> Error {
    Error::ContribNotConfigured(format!(
        "{provider} is not configured: set {} (or run `cua auth provider set {provider}`)",
        vars.join(" or ")
    ))
}

/// Base URL override from the environment (tests and self-hosted
/// deployments), else `default`.
pub fn base_url(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.trim_end_matches('/').to_string())
}

/// A JSON API with fixed auth headers. Errors carry the status and the
/// server's message, never a header value.
#[derive(Clone)]
pub struct Api {
    provider: &'static str,
    base: String,
    headers: Vec<(&'static str, Secret)>,
    http: reqwest::Client,
    /// The credential variable (named in 401/403 errors).
    credential_var: &'static str,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("provider", &self.provider)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// A raw HTTP answer.
#[derive(Clone, Debug)]
pub struct Answer {
    /// Status.
    pub status: u16,
    /// Body.
    pub body: Vec<u8>,
}

impl Api {
    /// An API at `base` sending `headers` (values are secrets).
    pub fn new(
        provider: &'static str,
        base: impl Into<String>,
        headers: Vec<(&'static str, Secret)>,
        credential_var: &'static str,
    ) -> Self {
        cua_sandbox_core::cua_spacesd_client::transport::ensure_crypto_provider();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .user_agent(concat!("cua-contrib/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        Self {
            provider,
            base: base.into().trim_end_matches('/').to_string(),
            headers,
            http,
            credential_var,
        }
    }

    /// The base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// A request to `path` (joined to the base) or an absolute URL.
    pub async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Answer> {
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.base, path)
        };
        let mut req = self.http.request(method.clone(), &url);
        for (k, v) in &self.headers {
            let mut value = reqwest::header::HeaderValue::from_str(v.expose()).map_err(|_| {
                Error::InvalidArgument(format!("{}: bad credential", self.provider))
            })?;
            value.set_sensitive(true);
            req = req.header(*k, value);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| {
            Error::Http(format!(
                "{} {method} {}: {}",
                self.provider,
                redact_path(path),
                e.without_url()
            ))
        })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| Error::Http(format!("{}: {}", self.provider, e.without_url())))?
            .to_vec();
        Ok(Answer { status, body })
    }

    /// A JSON request; non-2xx answers become typed errors.
    pub async fn json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_value).transpose()?;
        let a = self.send(method.clone(), path, body).await?;
        self.check(&method, path, &a)?;
        let bytes = if a.body.is_empty() {
            b"null".as_slice()
        } else {
            &a.body
        };
        serde_json::from_slice(bytes).map_err(|e| {
            Error::Http(format!(
                "{} {method} {}: unexpected response ({e})",
                self.provider,
                redact_path(path)
            ))
        })
    }

    /// A request whose answer body is ignored (2xx, or 404 when
    /// `missing_ok`).
    pub async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&impl Serialize>,
        missing_ok: bool,
    ) -> Result<()> {
        let body = body.map(serde_json::to_value).transpose()?;
        let a = self.send(method.clone(), path, body).await?;
        if missing_ok && a.status == 404 {
            return Ok(());
        }
        self.check(&method, path, &a)
    }

    /// Maps a non-2xx answer to an error.
    pub fn check(&self, method: &reqwest::Method, path: &str, a: &Answer) -> Result<()> {
        if (200..300).contains(&a.status) {
            return Ok(());
        }
        let msg = server_message(&a.body);
        let what = format!("{} {method} {}", self.provider, redact_path(path));
        Err(match a.status {
            401 | 403 => Error::ContribNotConfigured(format!(
                "{what}: the {} API refused the credentials in {} ({}): {msg}",
                self.provider, self.credential_var, a.status
            )),
            404 => Error::NotFound(format!("{what}: {msg}")),
            400 | 409 | 422 => Error::InvalidArgument(format!("{what}: {msg}")),
            429 => Error::Http(format!("{what}: rate limited: {msg}")),
            s => Error::Http(format!("{what}: HTTP {s}: {msg}")),
        })
    }
}

/// Paths may carry ids but never secrets; query strings are dropped.
fn redact_path(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

/// The server's error message (`message`, `error`, `detail`), else a
/// prefix of the body.
pub fn server_message(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        for k in ["message", "error", "detail", "msg"] {
            match v.get(k) {
                Some(serde_json::Value::String(s)) => return s.clone(),
                Some(o @ serde_json::Value::Object(_)) => {
                    if let Some(m) = o.get("message").and_then(|m| m.as_str()) {
                        return m.to_string();
                    }
                }
                _ => {}
            }
        }
    }
    let text = String::from_utf8_lossy(body);
    text.chars().take(300).collect()
}

/// A template / snapshot cache key: `cua-<16 hex>` over the pinned image
/// (digest when known) and every build input that changes the artifact.
/// Two creates with the same inputs reuse one build; a moved tag (new
/// digest) builds again.
pub fn template_key(image: &ProviderImage, inputs: &[(&str, String)]) -> String {
    let mut h = Sha256::new();
    h.update(b"cua-contrib-template-v1\n");
    let pinned = if image.digest.is_empty() {
        &image.pinned_ref
    } else {
        &image.digest
    };
    h.update(pinned.as_bytes());
    h.update(b"\n");
    h.update(image.kind.as_str().as_bytes());
    h.update(b"\n");
    h.update(image.arch.as_bytes());
    for (k, v) in inputs {
        h.update(b"\n");
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
    }
    let hex: String = h
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("cua-{hex}")
}

/// Polls `f` every `interval` until it returns `Some`, for at most
/// `timeout` and `max_polls` attempts (both bound the loop).
pub async fn poll<T, F, Fut>(
    what: &str,
    timeout: Duration,
    interval: Duration,
    max_polls: u32,
    mut f: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>>>,
{
    let deadline = Instant::now() + timeout;
    for _ in 0..max_polls.max(1) {
        if let Some(v) = f().await? {
            return Ok(v);
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(interval).await;
    }
    Err(Error::Timeout(format!("{what} within {timeout:?}")))
}

/// How many polls fit in `budget` at `interval`, plus one for the final
/// check. Saturates at `u32::MAX` instead of overflowing.
pub fn poll_count(budget: Duration, interval: Duration) -> u32 {
    let n = (budget.as_secs() / interval.as_secs().max(1)).max(1);
    n.saturating_add(1).min(u64::from(u32::MAX)) as u32
}

/// Shell-quotes one argument for `sh -c`.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// An argv as one `sh -c` line.
pub fn sh_join(argv: &[String]) -> String {
    argv.iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_sandbox_core::RunKind;

    fn image(digest: &str) -> ProviderImage {
        ProviderImage {
            reference: "ghcr.io/trycua/linux:24.04".into(),
            pinned_ref: format!("ghcr.io/trycua/linux@{digest}"),
            digest: digest.into(),
            kind: RunKind::Container,
            arch: "amd64".into(),
            spacesd: Some(true),
        }
    }

    #[test]
    fn template_key_follows_digest_and_inputs() {
        let a = template_key(&image("sha256:aa"), &[("cpu", "2".into())]);
        assert_eq!(a, template_key(&image("sha256:aa"), &[("cpu", "2".into())]));
        assert_ne!(a, template_key(&image("sha256:bb"), &[("cpu", "2".into())]));
        assert_ne!(a, template_key(&image("sha256:aa"), &[("cpu", "4".into())]));
        assert!(a.starts_with("cua-") && a.len() == 20, "{a}");
    }

    #[test]
    fn secrets_never_debug() {
        let s = Secret::new("e2b_live_value");
        assert!(!format!("{s:?}").contains("live"));
    }

    #[test]
    fn store_round_trip_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(dir.path().join("c.json"));
        store.set("e2b", "E2B_API_KEY", &Secret::new("k1")).unwrap();
        assert_eq!(store.get("e2b", "E2B_API_KEY").unwrap().expose(), "k1");
        assert_eq!(store.names()["e2b"], vec!["E2B_API_KEY".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(store.remove("e2b").unwrap());
        assert!(store.get("e2b", "E2B_API_KEY").is_none());
    }

    #[test]
    fn a_damaged_store_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(dir.path().join("c.json"));
        // The error names the file, and a temp directory's random name can
        // hold any short string: the key must be one it cannot.
        let key = "e2b_stored_key_value";
        let damaged = format!(r#"{{"e2b": {{"E2B_API_KEY": "{key}"}},"#);
        std::fs::write(store.path(), &damaged).unwrap();
        let e = store
            .set("daytona", "DAYTONA_API_KEY", &Secret::new("k2"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("damaged") && !e.contains(key), "{e}");
        assert!(store.remove("e2b").is_err());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), damaged);
    }

    #[test]
    fn changes_made_at_once_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for t in 0..8 {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    // As another process has it: its own store.
                    let store = CredentialStore::at(path);
                    start.wait();
                    for i in 0..5 {
                        store
                            .set(&format!("p{t}"), &format!("V{i}"), &Secret::new("v"))
                            .unwrap();
                    }
                });
            }
        });
        let names = CredentialStore::at(&path).names();
        assert_eq!(names.len(), 8, "{names:?}");
        assert!(names.values().all(|v| v.len() == 5), "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_key_is_never_written_through_a_file_that_was_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "").unwrap();
        std::os::unix::fs::symlink(&other, dir.path().join("c.json.tmp")).unwrap();
        let store = CredentialStore::at(dir.path().join("c.json"));
        store.set("e2b", "E2B_API_KEY", &Secret::new("k1")).unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "");
        assert!(!store.path().is_symlink());
        assert_eq!(store.get("e2b", "E2B_API_KEY").unwrap().expose(), "k1");
    }

    #[test]
    fn quoting() {
        assert_eq!(
            sh_join(&["echo".into(), "a b".into(), "it's".into()]),
            "echo 'a b' 'it'\\''s'"
        );
    }

    #[test]
    fn server_messages() {
        assert_eq!(server_message(br#"{"message":"nope"}"#), "nope");
        assert_eq!(server_message(br#"{"error":{"message":"deep"}}"#), "deep");
        assert_eq!(server_message(b"plain"), "plain");
    }

    #[test]
    fn poll_count_does_not_overflow_on_large_budgets() {
        assert_eq!(
            poll_count(Duration::from_secs(10), Duration::from_secs(2)),
            6
        );
        assert_eq!(
            poll_count(Duration::from_secs(0), Duration::from_secs(5)),
            2
        );
        assert_eq!(poll_count(Duration::from_secs(0), Duration::ZERO), 2);
        assert_eq!(
            poll_count(Duration::from_millis(500), Duration::from_millis(250)),
            2
        );
        assert_eq!(
            poll_count(Duration::MAX, Duration::from_secs(1)),
            u32::MAX,
            "saturates instead of overflowing"
        );
        assert_eq!(
            poll_count(Duration::from_secs(u64::MAX), Duration::from_secs(1)),
            u32::MAX,
        );
        assert_eq!(
            poll_count(Duration::from_secs(u32::MAX as u64), Duration::from_secs(1)),
            u32::MAX,
        );
    }
}
