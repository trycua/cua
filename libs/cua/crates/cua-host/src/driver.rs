//! Finding (or downloading) the cua-spacesd binary the service runs.
//!
//! Order: an explicit path, `CUA_SPACESD_BIN` (or the older `CUA_GUESTD_BIN` / `CUA_ENV_DRIVER_BIN`), a binary next to the
//! current executable (the app bundle / CLI install ships one), else the
//! release artifact:
//!
//! ```text
//! <release>/cua-spacesd-<os>-<arch>.tar.gz                 (the binary at the archive root)
//! <release>/cua-spacesd-<os>-<arch>.tar.gz.sigstore.json   (required: its Sigstore bundle)
//! release = https://github.com/<repo>/releases/download/cua-spacesd-v<version>
//! repo = the GitHub repository this build was released from
//!        (`CUA_RELEASE_REPOSITORY` at build time; default trycua/cua)
//! version = $CUA_SPACESD_VERSION | the released driver version (libs/cua-spacesd/VERSION)
//! os = linux | macos | windows, arch = x86_64 | aarch64
//! ```
//!
//! # Trust
//!
//! A checksum published in the release proves nothing: whoever can replace
//! the archive can replace the checksum. The archive must instead match its
//! keyless Sigstore bundle, whose certificate must name `cd-cua-spacesd.yml`
//! of `repo` running at the tag `cua-spacesd-v<version>`
//! ([`release_identity`]). Another release, branch, workflow or repository
//! does not verify. The check is made by cosign, a pinned release whose
//! SHA-256 is built in here ([`COSIGN_SHA256`]). (Digests of cua-spacesd
//! itself cannot be built in: its version is set before it is built.)
//!
//! A release that is missing, unsigned or signed by anything else is an
//! error: no other release stands in for it.
//!
//! `CUA_SPACESD_DOWNLOAD_BASE` names a server of the operator's own (a
//! mirror, a local build) to use instead of the release. Whoever sets it
//! vouches for that server, as with `CUA_SPACESD_BIN`; an artifact from
//! there is checked against the `<artifact>.sha256` next to it.

use crate::{Error, Result};
use sha2::Digest as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The cua-spacesd release this build downloads by default (the driver
/// is versioned and released on its own, `cua-spacesd-v<version>`).
pub const SPACESD_VERSION: &str = include_str!(concat!(env!("OUT_DIR"), "/cua-spacesd-VERSION"));

/// Binary file name for this OS.
pub fn binary_name() -> &'static str {
    if cfg!(windows) {
        "cua-spacesd.exe"
    } else {
        "cua-spacesd"
    }
}

/// `<os>-<arch>` of this build, as used in artifact names.
pub fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    format!("{os}-{}", std::env::consts::ARCH)
}

/// The artifact name for this platform.
pub fn artifact_name() -> String {
    format!("cua-spacesd-{}.tar.gz", platform())
}

/// `CUA_SPACESD_<name>`, else the older `CUA_GUESTD_<name>` or
/// `CUA_ENV_DRIVER_<name>` (the new name wins). Empty values count as unset.
fn spacesd_env(name: &str) -> Option<std::ffi::OsString> {
    [
        format!("CUA_SPACESD_{name}"),
        format!("CUA_GUESTD_{name}"),
        format!("CUA_ENV_DRIVER_{name}"),
    ]
    .iter()
    .find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()))
}

/// The GitHub repository whose releases this build downloads from. Release
/// workflows set `CUA_RELEASE_REPOSITORY` to `github.repository` at build
/// time, so a staging build fetches its own repository's cua-spacesd.
pub const RELEASE_REPOSITORY: &str = match option_env!("CUA_RELEASE_REPOSITORY") {
    Some(r) if !r.is_empty() => r,
    _ => "trycua/cua",
};

/// `CUA_SPACESD_DOWNLOAD_BASE`, when set.
fn download_base_override() -> Option<String> {
    spacesd_env("DOWNLOAD_BASE")
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.trim().is_empty())
        .map(|b| b.trim().trim_end_matches('/').to_string())
}

/// `CUA_SPACESD_VERSION`, when set.
fn version_override() -> Option<String> {
    spacesd_env("VERSION")
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().trim_start_matches('v').to_string())
}

/// `https://github.com/<repo>/releases/download/cua-spacesd-v<version>`.
fn release_base(version: &str) -> String {
    format!("https://github.com/{RELEASE_REPOSITORY}/releases/download/cua-spacesd-v{version}")
}

/// The cua-spacesd release to install: `CUA_SPACESD_VERSION`, else the one
/// this build pins.
fn release_version() -> Result<String> {
    let version = version_override().unwrap_or_else(|| SPACESD_VERSION.trim().to_string());
    check_version(&version)?;
    Ok(version)
}

/// `x.y.z` or `x.y.z-<suffix>`: it becomes part of a URL and of the signer
/// that is accepted.
fn check_version(version: &str) -> Result<()> {
    let (core, suffix) = match version.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (version, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    let ok = numbers.len() == 3
        && numbers
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && suffix.is_none_or(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!(
            "{version:?} is not a cua-spacesd version (like 1.2.3)"
        )))
    }
}

/// Where the binary comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverSource {
    /// A local file.
    Local(PathBuf),
    /// An artifact on the operator's own server (`CUA_SPACESD_DOWNLOAD_BASE`),
    /// checked against the checksum next to it.
    Download(String),
    /// A cua-spacesd release, checked against its signature.
    Release {
        /// Its version.
        version: String,
        /// Its artifact's URL.
        url: String,
    },
}

/// Resolves the source without touching the network.
pub fn locate(explicit: Option<&Path>) -> Result<DriverSource> {
    if let Some(p) = explicit {
        return if p.is_file() {
            Ok(DriverSource::Local(p.to_path_buf()))
        } else {
            Err(Error::InvalidArgument(format!(
                "cua-spacesd binary {} does not exist",
                p.display()
            )))
        };
    }
    if let Some(p) = spacesd_env("BIN") {
        let p = PathBuf::from(p);
        return if p.is_file() {
            Ok(DriverSource::Local(p))
        } else {
            Err(Error::InvalidArgument(format!(
                "CUA_SPACESD_BIN={} does not exist",
                p.display()
            )))
        };
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        // Next to the CLI (also a Cua Spaces app before 0.15), or in a macOS
        // bundle's Contents/Helpers (the app's own) or Contents/Resources.
        for candidate in [
            dir.join(binary_name()),
            dir.join("../Helpers").join(binary_name()),
            dir.join("../Resources").join(binary_name()),
        ] {
            if candidate.is_file() {
                return Ok(DriverSource::Local(candidate));
            }
        }
    }
    if let Some(base) = download_base_override() {
        return Ok(DriverSource::Download(format!(
            "{base}/{}",
            artifact_name()
        )));
    }
    let version = release_version()?;
    let url = format!("{}/{}", release_base(&version), artifact_name());
    Ok(DriverSource::Release { version, url })
}

/// Puts the driver at `dest` (copying a local binary or downloading and
/// verifying the release artifact) and makes it executable.
pub async fn install_to(source: &DriverSource, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staged = match source {
        DriverSource::Local(p) => {
            if same_file(p, dest) {
                return Ok(());
            }
            Staged::write(dest, &mut std::fs::File::open(p)?)?
        }
        DriverSource::Download(url) => {
            let bytes = download_verified(url).await?;
            Staged::write(dest, &mut extract_binary(&bytes)?.as_slice())?
        }
        DriverSource::Release { version, url } => {
            let work = dest.parent().unwrap_or(Path::new("."));
            let bytes = download_release(version, url, &Cosign::pinned()?, work).await?;
            Staged::write(dest, &mut extract_binary(&bytes)?.as_slice())?
        }
    };
    replace_file(&staged.0, dest, |from, to| std::fs::rename(from, to))
}

/// A complete, executable copy waiting beside its destination, deleted when
/// it is not moved there. Its name is its own and it is created exclusively:
/// with one shared name, two installs at once (the app and the CLI) wrote
/// into the same file, and one of them installed the mix.
struct Staged(PathBuf);

impl Staged {
    fn write(dest: &Path, from: &mut dyn std::io::Read) -> Result<Self> {
        let mut name = std::ffi::OsString::from(".");
        name.push(dest.file_name().unwrap_or_default());
        name.push(format!(".{:016x}.partial", rand::random::<u64>()));
        let path = dest.with_file_name(name);
        let mut file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let staged = Self(path);
        std::io::copy(from, &mut file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The path [`install_to`] renames a running executable aside to on Windows so
/// the replacement binary can take `dest`'s name.
pub(crate) fn aside_path(dest: &Path) -> PathBuf {
    dest.with_extension("old")
}

/// Moves `tmp` over `dest`. Windows will not overwrite or delete a running
/// executable (`os error 5` or `32`), which is what a second setup on a
/// machine whose host service is already up hit at the download stage
/// (the service holds `cua-spacesd.exe` open). It does allow renaming it,
/// so the running copy is moved aside to `<dest>.old` and the new one takes
/// its name; the old copy goes on the next install, once it has exited.
/// The same bytes are left alone: nothing to replace.
fn replace_file(
    tmp: &Path,
    dest: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    if same_bytes(tmp, dest) {
        let _ = std::fs::remove_file(tmp);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
        }
        return Ok(());
    }
    let aside = aside_path(dest);
    let _ = std::fs::remove_file(&aside);
    match rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(first) if dest.exists() => {
            rename(dest, &aside).map_err(|_| first)?;
            rename(tmp, dest).inspect_err(|_| {
                let _ = rename(&aside, dest);
            })?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) if ma.len() == mb.len() => {
            matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Upper bound for a driver archive (the binary is tens of MiB).
const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;

/// Whether `url` may be fetched: HTTPS, or plain HTTP to a loopback host
/// (a local mirror or test server). Anything else is refused.
fn allowed_download_url(url: &url::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

/// Why a download failed: `missing` when the file is not there (HTTP
/// 404/410: a release that never published or is still a draft).
#[derive(Debug)]
pub(crate) struct FetchError {
    missing: bool,
    /// Worth trying again: no connection, a timeout, a dropped transfer,
    /// or a 5xx / 429 from the server or its CDN.
    transient: bool,
    message: String,
}

impl FetchError {
    fn other(message: String) -> Self {
        Self {
            missing: false,
            transient: false,
            message,
        }
    }

    fn network(message: String, e: &reqwest::Error) -> Self {
        Self {
            missing: false,
            transient: e.is_connect() || e.is_timeout() || e.is_body() || e.is_request(),
            message,
        }
    }

    fn status(message: String, status: reqwest::StatusCode) -> Self {
        Self {
            missing: is_missing(status),
            transient: status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS,
            message,
        }
    }
}

/// Times a download is tried again after a transient failure.
const FETCH_RETRIES: u32 = 3;
/// The first wait before trying again (doubling each time).
#[cfg(not(test))]
const FETCH_RETRY_BASE: Duration = Duration::from_secs(1);
#[cfg(test)]
const FETCH_RETRY_BASE: Duration = Duration::from_millis(5);

impl From<FetchError> for Error {
    fn from(e: FetchError) -> Self {
        Error::Download(e.message)
    }
}

fn is_missing(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE
}

fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .user_agent(concat!("cua-host/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if allowed_download_url(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("refusing a redirect to a non-HTTPS URL")
            }
        }))
        .build()
        .map_err(|e| Error::Download(e.to_string()))
}

/// Downloads `url` and checks it against the published `<url>.sha256`.
/// Fails closed: a missing or mismatched checksum, a non-HTTPS URL, or a
/// redirect to one is an error.
pub async fn download_verified(url: &str) -> Result<Vec<u8>> {
    Ok(fetch_verified(url).await?)
}

async fn fetch_verified(url: &str) -> std::result::Result<Vec<u8>, FetchError> {
    let bytes = fetch(url, MAX_ARCHIVE_BYTES).await?;
    let sum_url = format!("{url}.sha256");
    let sum = fetch(&sum_url, MAX_SIDECAR_BYTES)
        .await
        .map_err(|e| FetchError {
            message: format!("{} (a published checksum is required)", e.message),
            ..e
        })?;
    let expected = String::from_utf8_lossy(&sum)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    check_sha256(url, &bytes, &expected).map_err(FetchError::other)?;
    Ok(bytes)
}

fn check_sha256(what: &str, bytes: &[u8], expected: &str) -> std::result::Result<(), String> {
    let actual = hex::encode(sha2::Sha256::digest(bytes));
    if expected.len() != 64 || expected != actual {
        return Err(format!(
            "{what}: sha256 mismatch (expected {expected}, got {actual})"
        ));
    }
    Ok(())
}

/// Upper bound for a checksum or signature file.
const MAX_SIDECAR_BYTES: usize = 1024 * 1024;

/// `GET url`, at most `max` bytes, tried again after a transient failure.
pub(crate) async fn fetch(url: &str, max: usize) -> std::result::Result<Vec<u8>, FetchError> {
    let mut delay = FETCH_RETRY_BASE;
    let mut attempt = 0;
    loop {
        match fetch_once(url, max).await {
            Err(e) if e.transient && attempt < FETCH_RETRIES => {
                attempt += 1;
                tracing::warn!(attempt, "download failed, retrying: {}", e.message);
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            r => return r,
        }
    }
}

async fn fetch_once(url: &str, max: usize) -> std::result::Result<Vec<u8>, FetchError> {
    let parsed = url::Url::parse(url).map_err(|e| FetchError::other(format!("{url}: {e}")))?;
    if !allowed_download_url(&parsed) {
        return Err(FetchError::other(format!(
            "{url}: refusing a non-HTTPS download"
        )));
    }
    let http =
        http_client(Duration::from_secs(600)).map_err(|e| FetchError::other(e.to_string()))?;
    let network = |e: reqwest::Error| FetchError::network(format!("{url}: {e}"), &e);
    let mut resp = http.get(url).send().await.map_err(network)?;
    if !resp.status().is_success() {
        return Err(FetchError::status(
            format!("{url}: HTTP {}", resp.status()),
            resp.status(),
        ));
    }
    let too_large = || FetchError::other(format!("{url}: larger than {max} bytes"));
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(network)? {
        if bytes.len() + chunk.len() > max {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The pinned cosign release (also `.github/scripts/fetch_static_spacesd.sh`'s).
pub const COSIGN_VERSION: &str = "3.1.7";

/// SHA-256 of each cosign binary of [`COSIGN_VERSION`], from the release's
/// signed `cosign_checksums.txt`; update them with the version.
pub const COSIGN_SHA256: [(&str, &str); 5] = [
    (
        "cosign-linux-amd64",
        "51c91de4d1a42872db0067b48518175e8cb08f6c1d53c21bdc8cb1c552f53afe",
    ),
    (
        "cosign-linux-arm64",
        "c84ae4e7cf6e53144927a255cc74f160d737d916332d2e78eec681ec33b90977",
    ),
    (
        "cosign-darwin-amd64",
        "95e7b4de8ede9874d7e3550e80ba792341490fa6ad33b8dd704dec9fa86943b6",
    ),
    (
        "cosign-darwin-arm64",
        "b631fe3891235e5359c0564b789b958862b36cb16ef476954caac7e57c150522",
    ),
    (
        "cosign-windows-amd64.exe",
        "be12bfd0f59136ea1c044edbca976a15b448a931239c58e020edc90dd6721695",
    ),
];

/// The OIDC issuer of GitHub Actions, which signs the releases.
const RELEASE_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// The only signer accepted for cua-spacesd `version`: the release workflow
/// of [`RELEASE_REPOSITORY`] running at that release's tag.
pub fn release_identity(version: &str) -> String {
    format!(
        "https://github.com/{RELEASE_REPOSITORY}/.github/workflows/cd-cua-spacesd.yml\
         @refs/tags/cua-spacesd-v{version}"
    )
}

/// The cosign to download and the SHA-256 it must have.
struct Cosign {
    url: String,
    sha256: String,
}

impl Cosign {
    fn pinned() -> Result<Self> {
        Self::pinned_for(std::env::consts::OS, std::env::consts::ARCH)
    }

    fn pinned_for(os: &str, arch: &str) -> Result<Self> {
        let asset = match (os, arch) {
            ("linux", "x86_64") => "cosign-linux-amd64",
            ("linux", "aarch64") => "cosign-linux-arm64",
            ("macos", "x86_64") => "cosign-darwin-amd64",
            ("macos", "aarch64") => "cosign-darwin-arm64",
            // No Arm build is published; Windows emulates the x64 one.
            ("windows", "x86_64" | "aarch64") => "cosign-windows-amd64.exe",
            _ => "",
        };
        let Some((_, sha256)) = COSIGN_SHA256.iter().find(|(a, _)| *a == asset) else {
            return Err(Error::Download(format!(
                "cua-spacesd's signature cannot be checked on {os} {arch}: no cosign is pinned for it"
            )));
        };
        Ok(Self {
            url: format!(
                "https://github.com/sigstore/cosign/releases/download/v{COSIGN_VERSION}/{asset}"
            ),
            sha256: sha256.to_string(),
        })
    }
}

/// A private directory, removed when dropped.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new(parent: &Path) -> std::io::Result<Self> {
        // Absolute: cosign runs in it, and has it as its HOME.
        let dir = std::path::absolute(parent)?.join(format!(
            ".cua-spacesd-verify.{:016x}",
            rand::random::<u64>()
        ));
        // Fails when it exists: never someone else's directory.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&dir)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::DirBuilder::new().create(&dir)?;
        }
        Ok(Self(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Downloads the release `version`'s artifact at `url` and returns it only
/// when its Sigstore bundle proves the release workflow signed those bytes at
/// that release's tag. `parent` holds the check's files while it runs.
async fn download_release(
    version: &str,
    url: &str,
    cosign: &Cosign,
    parent: &Path,
) -> Result<Vec<u8>> {
    check_version(version)?;
    let bundle_url = format!("{url}.sigstore.json");
    let (archive, bundle) = tokio::try_join!(
        fetch(url, MAX_ARCHIVE_BYTES),
        fetch(&bundle_url, MAX_SIDECAR_BYTES)
    )
    .map_err(|e| {
        if e.missing {
            unavailable(version, &e.message)
        } else {
            e.into()
        }
    })?;
    let verifier = fetch(&cosign.url, MAX_ARCHIVE_BYTES).await?;
    check_sha256(&cosign.url, &verifier, &cosign.sha256).map_err(Error::Download)?;

    let work = WorkDir::new(parent)?;
    let program = work.0.join(if cfg!(windows) {
        "cosign.exe"
    } else {
        "cosign"
    });
    std::fs::write(&program, verifier)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
    }
    std::fs::write(work.0.join("artifact"), &archive)?;
    std::fs::write(work.0.join("bundle.json"), bundle)?;

    // Tried again because cosign reads Sigstore's trust root over the network.
    let mut delay = FETCH_RETRY_BASE;
    let mut attempt = 0;
    loop {
        match verify_signature(&program, &work.0, version).await {
            Ok(()) => return Ok(archive),
            Err(e) if attempt < FETCH_RETRIES => {
                attempt += 1;
                tracing::warn!(attempt, "signature check failed, retrying: {e}");
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            Err(e) => {
                return Err(Error::Download(format!(
                    "{url} has no valid signature from cua-spacesd {version}'s release; \
                     not installing it. Details: {e}"
                )));
            }
        }
    }
}

/// How long one signature check may take.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(120);

/// The variables cosign gets: how to reach the network, and what Windows
/// programs need to start. The rest stay out, since some (`SIGSTORE_*`,
/// `COSIGN_*`, `TUF_*`) change which signers it trusts.
const VERIFY_ENV: [&str; 12] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "SystemRoot",
    "SystemDrive",
];

/// Checks `work/artifact` against `work/bundle.json` for [`release_identity`].
async fn verify_signature(
    program: &Path,
    work: &Path,
    version: &str,
) -> std::result::Result<(), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("verify-blob")
        .arg("--bundle")
        .arg(work.join("bundle.json"))
        .args(["--certificate-oidc-issuer", RELEASE_ISSUER])
        .args(["--certificate-identity", &release_identity(version)])
        .args([
            "--certificate-github-workflow-repository",
            RELEASE_REPOSITORY,
        ])
        .arg("--certificate-github-workflow-ref")
        .arg(format!("refs/tags/cua-spacesd-v{version}"))
        .arg(work.join("artifact"))
        .current_dir(work)
        .env_clear()
        .envs(
            VERIFY_ENV
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .env("TUF_ROOT", work.join("tuf"))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for home in ["HOME", "USERPROFILE", "TMPDIR", "TEMP", "TMP"] {
        cmd.env(home, work);
    }
    let out = tokio::time::timeout(VERIFY_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("cosign did not finish in {} s", VERIFY_TIMEOUT.as_secs()))?
        .map_err(|e| format!("running cosign: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let why = text
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no output");
    Err(format!("cosign: {why} ({})", out.status))
}

/// The error when a release is not there: a plain sentence first, the raw
/// cause last.
fn unavailable(version: &str, detail: &str) -> Error {
    Error::Download(format!(
        "cua-spacesd {version} (the Cua host service this version of Cua needs) is not \
         available to download, or its signature is not. Try again later, or update Cua. \
         Details: {detail}"
    ))
}

/// Finds the driver binary in a `.tar.gz` (at the root or in a directory).
pub fn extract_binary(archive: &[u8]) -> Result<Vec<u8>> {
    let gz = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(gz);
    for entry in tar
        .entries()
        .map_err(|e| Error::Download(format!("archive: {e}")))?
    {
        let mut entry = entry.map_err(|e| Error::Download(format!("archive: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| Error::Download(format!("archive: {e}")))?
            .into_owned();
        if path.file_name().and_then(|n| n.to_str()) == Some(binary_name())
            && entry.header().entry_type().is_file()
        {
            let mut out = Vec::new();
            entry
                .by_ref()
                .take(MAX_ARCHIVE_BYTES as u64)
                .read_to_end(&mut out)
                .map_err(|e| Error::Download(format!("archive: {e}")))?;
            return Ok(out);
        }
    }
    Err(Error::Download(format!("archive has no {}", binary_name())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_locked_driver_moves_it_aside() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, dest) = (dir.path().join("d.partial"), dir.path().join("d.exe"));
        std::fs::write(&dest, b"old").unwrap();
        std::fs::write(&tmp, b"new").unwrap();
        // Windows: overwriting the running exe is refused, renaming it is not.
        let locked = |from: &Path, to: &Path| {
            if to.exists() {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                std::fs::rename(from, to)
            }
        };
        replace_file(&tmp, &dest, locked).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.path().join("d.old")).unwrap(), b"old");
        // A later install clears the stale copy.
        std::fs::write(&tmp, b"newer").unwrap();
        replace_file(&tmp, &dest, locked).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"newer");
    }

    /// Installs running at once each install a whole driver, and leave
    /// nothing else behind (also not when they fail).
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_installs_never_mix() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bin").join("cua-spacesd");
        const LEN: usize = 4 * 1024 * 1024;
        for _ in 0..5 {
            let mut tasks = Vec::new();
            for n in 0..8u8 {
                let source = dir.path().join(format!("source-{n}"));
                std::fs::write(&source, vec![n; LEN]).unwrap();
                let dest = dest.clone();
                tasks.push(tokio::spawn(async move {
                    install_to(&DriverSource::Local(source), &dest).await
                }));
            }
            for t in tasks {
                t.await.unwrap().unwrap();
            }
            let got = std::fs::read(&dest).unwrap();
            assert_eq!(got.len(), LEN);
            assert!(got.iter().all(|b| *b == got[0]), "a mixed driver");
        }
        let missing = DriverSource::Local(dir.path().join("missing"));
        assert!(install_to(&missing, &dest).await.is_err());
        let left = std::fs::read_dir(dest.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "only the driver stays");
    }

    #[test]
    fn an_unchanged_driver_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, dest) = (dir.path().join("d.partial"), dir.path().join("d.exe"));
        std::fs::write(&dest, b"same").unwrap();
        std::fs::write(&tmp, b"same").unwrap();
        replace_file(&tmp, &dest, |_, _| panic!("must not rename")).unwrap();
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"same");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::write(&tmp, b"same").unwrap();
            replace_file(&tmp, &dest, |_, _| panic!("must not rename")).unwrap();
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "execute bits are repaired");
        }
    }

    #[test]
    fn a_failed_replace_restores_the_old_driver() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, dest) = (dir.path().join("d.partial"), dir.path().join("d.exe"));
        std::fs::write(&dest, b"old").unwrap();
        std::fs::write(&tmp, b"new").unwrap();
        let n = std::cell::Cell::new(0);
        let r = replace_file(&tmp, &dest, |from, to| {
            n.set(n.get() + 1);
            // tmp -> dest always fails; dest -> aside and the restore work.
            if from == tmp {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                std::fs::rename(from, to)
            }
        });
        assert!(r.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    }

    pub(crate) fn tar_gz(name: &str, content: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, name, content).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn downloads_the_released_driver_version_by_default() {
        let v = SPACESD_VERSION.trim();
        assert!(
            v.split('.').count() == 3 && v.split('.').all(|p| p.parse::<u32>().is_ok()),
            "{v:?}"
        );
        if spacesd_env("VERSION").is_none() {
            assert_eq!(release_version().unwrap(), v);
        }
        assert!(release_base(v).ends_with(&format!("/cua-spacesd-v{v}")));
    }

    #[test]
    fn extracts_the_binary_from_a_subdirectory() {
        let archive = tar_gz(&format!("dist/{}", binary_name()), b"#!bin");
        assert_eq!(extract_binary(&archive).unwrap(), b"#!bin");
        let other = tar_gz("README", b"x");
        assert!(extract_binary(&other).is_err());
    }

    #[test]
    fn explicit_paths_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("drv");
        assert!(locate(Some(&bin)).is_err());
        std::fs::write(&bin, b"x").unwrap();
        assert_eq!(locate(Some(&bin)).unwrap(), DriverSource::Local(bin));
    }

    #[tokio::test]
    async fn downloads_refuse_non_https_urls() {
        for url in [
            "http://example.com/a.tar.gz",
            "ftp://example.com/a.tar.gz",
            "file:///etc/passwd",
            "http://10.0.0.1/a.tar.gz",
        ] {
            let err = download_verified(url).await.unwrap_err();
            assert!(err.to_string().contains("non-HTTPS"), "{url}: {err}");
        }
        for ok in [
            "https://github.com/a",
            "http://127.0.0.1:1/a",
            "http://localhost/a",
            "http://[::1]/a",
        ] {
            assert!(allowed_download_url(&url::Url::parse(ok).unwrap()), "{ok}");
        }
    }

    #[tokio::test]
    async fn downloads_refuse_redirects_off_https() {
        use axum::{Router, response::Redirect, routing::get};
        let app = Router::new().route(
            "/a.tar.gz",
            get(|| async { Redirect::temporary("http://example.invalid/a.tar.gz") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let err = download_verified(&format!("http://{addr}/a.tar.gz"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("redirect"), "{err}");
    }

    async fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        use axum::{Router, routing::get};
        let mut app = Router::new();
        for (path, body) in files {
            app = app.route(path, get(move || async move { body.clone() }));
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn downloads_verify_the_published_checksum() {
        let archive = tar_gz(binary_name(), b"driver-bytes");
        let good = hex::encode(sha2::Sha256::digest(&archive));
        let base = serve(vec![
            ("/ok/a.tar.gz", archive.clone()),
            (
                "/ok/a.tar.gz.sha256",
                format!("{good}  a.tar.gz\n").into_bytes(),
            ),
            ("/bad/a.tar.gz", archive.clone()),
            ("/bad/a.tar.gz.sha256", b"00ff\n".to_vec()),
            ("/nosum/a.tar.gz", archive.clone()),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bin").join(binary_name());
        install_to(
            &DriverSource::Download(format!("{base}/ok/a.tar.gz")),
            &dest,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"driver-bytes");
        let err = install_to(
            &DriverSource::Download(format!("{base}/bad/a.tar.gz")),
            &dest,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        let nosum = install_to(
            &DriverSource::Download(format!("{base}/nosum/a.tar.gz")),
            &dest,
        )
        .await
        .unwrap_err();
        assert!(
            nosum.to_string().contains("checksum is required"),
            "{nosum}"
        );
        let missing = install_to(
            &DriverSource::Download(format!("{base}/none.tar.gz")),
            &dest,
        )
        .await
        .unwrap_err();
        assert!(missing.to_string().contains("404"), "{missing}");
    }

    #[test]
    fn a_version_is_only_ever_a_version() {
        for ok in ["0.25.6", "1.2.3-rc.1", "10.0.0-nightly.20261228"] {
            check_version(ok).unwrap();
        }
        for bad in [
            "",
            "latest",
            "1.2",
            "1.2.3.4",
            "1..3",
            "1.2.3-",
            "1.2.3/../../x",
            "1.2.3@x",
            "1.2.3 ",
            "1.2.3-a b",
            "+1.2.3",
        ] {
            assert!(check_version(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_released_platform_has_a_pinned_verifier() {
        for (os, arch) in [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
            ("windows", "x86_64"),
        ] {
            let c = Cosign::pinned_for(os, arch).unwrap();
            assert!(
                c.sha256.len() == 64 && c.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "{os} {arch}"
            );
            assert!(c.url.starts_with("https://") && c.url.contains(COSIGN_VERSION));
        }
        assert!(Cosign::pinned_for("linux", "riscv64").is_err());
        assert!(Cosign::pinned_for("freebsd", "x86_64").is_err());
    }

    #[cfg(unix)]
    mod release {
        use super::*;

        /// Accepts an artifact when the bundle is `<sha256 of it> <identity>`
        /// for the identity asked for, and only with an environment of its own.
        const FAKE_COSIGN: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
[ "$1" = verify-blob ] || exit 2
shift
while [ $# -gt 1 ]; do
  case "$1" in
    --bundle) bundle=$2 ;;
    --certificate-oidc-issuer) issuer=$2 ;;
    --certificate-identity) identity=$2 ;;
    --certificate-github-workflow-repository) repo=$2 ;;
    --certificate-github-workflow-ref) ref=$2 ;;
    *) echo "unexpected $1" >&2; exit 2 ;;
  esac
  shift 2
done
[ "$issuer" = https://token.actions.githubusercontent.com ] || exit 3
[ "$identity" = "https://github.com/$repo/.github/workflows/cd-cua-spacesd.yml@$ref" ] || exit 4
[ -n "$TUF_ROOT" ] && [ "$HOME" = "$(dirname "$1")" ] || exit 5
sum=$( (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | cut -d' ' -f1)
[ "$(cat "$bundle")" = "$sum $identity" ] && exit 0
echo "Error: none of the expected identities matched" >&2
exit 1
"#;

        fn signed(archive: &[u8], version: &str) -> Vec<u8> {
            format!(
                "{} {}",
                hex::encode(sha2::Sha256::digest(archive)),
                release_identity(version)
            )
            .into_bytes()
        }

        struct Fake {
            base: String,
            dir: tempfile::TempDir,
        }

        impl Fake {
            /// Serves `/a.tar.gz` (when given), its bundle (when given) and
            /// the fake cosign.
            async fn new(archive: Option<Vec<u8>>, bundle: Option<Vec<u8>>) -> Self {
                let mut files = vec![("/cosign", FAKE_COSIGN.as_bytes().to_vec())];
                if let Some(a) = archive {
                    // A checksum that matches must not be enough.
                    let sum = hex::encode(sha2::Sha256::digest(&a));
                    files.push(("/a.tar.gz.sha256", sum.into_bytes()));
                    files.push(("/a.tar.gz", a));
                }
                if let Some(b) = bundle {
                    files.push(("/a.tar.gz.sigstore.json", b));
                }
                Self {
                    base: serve(files).await,
                    dir: tempfile::tempdir().unwrap(),
                }
            }

            fn cosign(&self) -> Cosign {
                Cosign {
                    url: format!("{}/cosign", self.base),
                    sha256: hex::encode(sha2::Sha256::digest(FAKE_COSIGN)),
                }
            }

            async fn download(&self, version: &str) -> Result<Vec<u8>> {
                let r = download_release(
                    version,
                    &format!("{}/a.tar.gz", self.base),
                    &self.cosign(),
                    self.dir.path(),
                )
                .await;
                assert_eq!(
                    std::fs::read_dir(self.dir.path()).unwrap().count(),
                    0,
                    "the check leaves nothing behind"
                );
                r
            }
        }

        #[tokio::test]
        async fn a_release_signed_at_its_tag_is_used() {
            let archive = tar_gz(binary_name(), b"v0.2.0");
            let bundle = signed(&archive, "0.2.0");
            let fake = Fake::new(Some(archive), Some(bundle)).await;
            let got = fake.download("0.2.0").await.unwrap();
            assert_eq!(extract_binary(&got).unwrap(), b"v0.2.0");
        }

        #[tokio::test]
        async fn a_changed_or_replayed_release_is_refused() {
            let archive = tar_gz(binary_name(), b"v0.2.0");
            let changed = tar_gz(binary_name(), b"changed");
            for (what, served, bundle) in [
                ("changed archive", changed, signed(&archive, "0.2.0")),
                (
                    "another release's signature",
                    archive.clone(),
                    signed(&archive, "0.1.9"),
                ),
                (
                    "no signature in the bundle",
                    archive.clone(),
                    b"{}".to_vec(),
                ),
            ] {
                let fake = Fake::new(Some(served), Some(bundle)).await;
                let err = fake.download("0.2.0").await.unwrap_err().to_string();
                assert!(err.contains("no valid signature"), "{what}: {err}");
                assert!(err.contains("expected identities"), "{what}: {err}");
            }
        }

        #[tokio::test]
        async fn an_unsigned_or_missing_release_is_an_error_not_another_release() {
            let archive = tar_gz(binary_name(), b"v0.2.0");
            for archive in [Some(archive), None] {
                let fake = Fake::new(archive, None).await;
                let err = fake.download("0.2.0").await.unwrap_err();
                assert_eq!(err.http_status(), Some(404), "{err}");
                assert!(
                    err.to_string()
                        .starts_with("download: cua-spacesd 0.2.0 (the Cua host service"),
                    "{err}"
                );
            }
        }

        #[tokio::test]
        async fn a_changed_verifier_never_runs() {
            let archive = tar_gz(binary_name(), b"v0.2.0");
            let bundle = signed(&archive, "0.2.0");
            let fake = Fake::new(Some(archive), Some(bundle)).await;
            let cosign = Cosign {
                sha256: "0".repeat(64),
                ..fake.cosign()
            };
            let url = format!("{}/a.tar.gz", fake.base);
            let err = download_release("0.2.0", &url, &cosign, fake.dir.path())
                .await
                .unwrap_err();
            assert!(err.to_string().contains("sha256 mismatch"), "{err}");
            assert_eq!(std::fs::read_dir(fake.dir.path()).unwrap().count(), 0);
        }
    }

    /// The real pinned release with the real cosign: it installs, and the
    /// same bytes are refused as any other version.
    #[tokio::test]
    #[ignore = "downloads the published release and cosign (about 150 MB)"]
    async fn the_published_release_verifies() {
        let version = SPACESD_VERSION.trim();
        let url = format!("{}/{}", release_base(version), artifact_name());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(binary_name());
        let source = DriverSource::Release {
            version: version.into(),
            url: url.clone(),
        };
        install_to(&source, &dest).await.unwrap();
        assert!(std::fs::metadata(&dest).unwrap().len() > 1 << 20);
        let err = download_release("0.0.1", &url, &Cosign::pinned().unwrap(), dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no valid signature"), "{err}");
    }

    /// A CDN that answers 503 (or drops the connection) a couple of times
    /// is tried again; a 404 is not, and
    /// a server that keeps failing gives up after the retries.
    #[tokio::test]
    async fn downloads_retry_transient_failures_but_not_missing_files() {
        use axum::{Router, http::StatusCode, routing::get};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let archive = tar_gz(binary_name(), b"driver-bytes");
        let sum = format!(
            "{}  a.tar.gz\n",
            hex::encode(sha2::Sha256::digest(&archive))
        );
        let (flaky, down, gone) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let app = Router::new()
            .route(
                "/flaky/a.tar.gz",
                get({
                    let (n, body) = (flaky.clone(), archive.clone());
                    move || async move {
                        if n.fetch_add(1, Ordering::SeqCst) < 2 {
                            (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
                        } else {
                            (StatusCode::OK, body)
                        }
                    }
                }),
            )
            .route("/flaky/a.tar.gz.sha256", get(move || async move { sum }))
            .route(
                "/down/a.tar.gz",
                get({
                    let n = down.clone();
                    move || async move {
                        n.fetch_add(1, Ordering::SeqCst);
                        StatusCode::BAD_GATEWAY
                    }
                }),
            )
            .route(
                "/gone/a.tar.gz",
                get({
                    let n = gone.clone();
                    move || async move {
                        n.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NOT_FOUND
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        assert_eq!(
            download_verified(&format!("{base}/flaky/a.tar.gz"))
                .await
                .unwrap(),
            archive
        );
        assert_eq!(flaky.load(Ordering::SeqCst), 3);

        let err = download_verified(&format!("{base}/down/a.tar.gz"))
            .await
            .unwrap_err();
        assert_eq!(down.load(Ordering::SeqCst), 1 + FETCH_RETRIES as usize);
        assert_eq!(err.http_status(), Some(502), "{err}");

        let err = download_verified(&format!("{base}/gone/a.tar.gz"))
            .await
            .unwrap_err();
        assert_eq!(gone.load(Ordering::SeqCst), 1);
        assert_eq!(err.http_status(), Some(404), "{err}");

        // Nothing listening: refused at once, tried again, then given up.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let err = download_verified(&format!("http://{addr}/a.tar.gz"))
            .await
            .unwrap_err();
        assert_eq!(err.http_status(), None, "{err}");
    }
}
