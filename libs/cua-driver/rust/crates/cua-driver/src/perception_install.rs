// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver perception install|status|remove`: the optional
//! `cua-perception` worker bundle behind `parse_visual_regions`.
//!
//! One bundle lives in `<product home>/perception`. Installing it is always an
//! explicit command. An official install verifies the publisher's Ed25519
//! signature over the release catalog, and through it the exact size and
//! SHA-256 of the archive, before anything is unpacked. Every install is
//! staged next to the bundle and renamed into place, so a failed one leaves
//! the previous bundle as it was.

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use base64::Engine as _;
use semver::{Version, VersionReq};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use cua_driver_core::perception_client::{
    PerceptionClient, PerceptionClientResolver, PerceptionWorkerConfig,
};

const ID: &str = "cua-perception";
const PROTOCOL_VERSION: u32 = 1;
/// The newest published `cua-perception-v*` release. Advance it only after the
/// release and its assets are public.
const DEFAULT_VERSION: &str = "0.2.1";
const RELEASES: &str = "https://github.com/trycua/cua/releases/download";
/// Publisher key `cua-extension-ed25519-2026-09`, as in
/// `.github/releases/cua-perception/trust-root.json`.
const PUBLISHER_KEY: [u8; 32] = [
    0xe9, 0x2d, 0xf5, 0x3e, 0x93, 0x1b, 0x89, 0xe6, 0x86, 0x8a, 0xba, 0x65, 0xe6, 0xbd, 0xec, 0x35,
    0x19, 0x6c, 0x57, 0x5b, 0x9f, 0x38, 0xfc, 0xb0, 0xe8, 0x8b, 0x74, 0xa3, 0x19, 0x8d, 0x92, 0x8a,
];
/// Replaces the worker executable; for developing `cua-perception`.
const WORKER_OVERRIDE: &str = "CUA_PERCEPTION_BIN";

const MANIFEST: &str = "extension.json";
const RUNTIME_CONTRACT: &str = "metadata/runtime-contract.json";
const MODEL_MANIFEST: &str = "model-manifest.json";
const RECORD: &str = ".install.json";

const MAX_CATALOG_BYTES: u64 = 64 * 1024;

const USAGE: &str = "usage: cua-driver perception install [<version>] | install --local <archive-or-dir> | status [--json] | remove";

/// The release target of a bundle this build can run. The worker is its own
/// process, so a GNU build of the Driver on Windows runs the MSVC worker.
fn target() -> String {
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "windows" => "pc-windows-msvc",
        "linux" if cfg!(target_env = "musl") => "unknown-linux-musl",
        "linux" => "unknown-linux-gnu",
        other => other,
    };
    format!("{}-{system}", std::env::consts::ARCH)
}

#[derive(Debug, PartialEq)]
enum Command {
    Install(Source),
    Status { json: bool },
    Remove,
}

#[derive(Debug, PartialEq)]
enum Source {
    Release(String),
    Local(PathBuf),
}

fn parse_args(args: &[String]) -> Result<Command> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(match args.as_slice() {
        ["install"] => Command::Install(Source::Release(DEFAULT_VERSION.to_owned())),
        ["install", "--local", path] => Command::Install(Source::Local(path.into())),
        ["install", version] if Version::parse(version).is_ok() => {
            Command::Install(Source::Release((*version).to_owned()))
        }
        ["status"] => Command::Status { json: false },
        ["status", "--json"] => Command::Status { json: true },
        ["remove"] => Command::Remove,
        _ => bail!("{USAGE}"),
    })
}

pub(crate) fn run(args: &[String]) {
    let command = parse_args(args).unwrap_or_else(|error| {
        eprintln!("{error}");
        crate::cli::exit(64);
    });
    if let Err(error) = Store::for_user().and_then(|store| execute(&store, &command)) {
        eprintln!("cua-driver perception: {error:#}");
        crate::cli::exit(1);
    }
}

fn execute(store: &Store, command: &Command) -> Result<()> {
    match command {
        Command::Install(source) => {
            let bundle = store.install(source)?;
            println!("Installed {}", bundle.describe());
        }
        Command::Status { json } => {
            let cli = crate::bundle::cli_name();
            match store.installed()? {
                Some(bundle) if *json => println!("{:#}", bundle.status()),
                None if *json => println!("{:#}", json!({ "installed": false })),
                Some(bundle) => println!("{}", bundle.describe()),
                None => println!("{ID} is not installed. Run `{cli} perception install`."),
            }
        }
        Command::Remove if store.remove()? => println!("Removed {ID}."),
        Command::Remove => println!("{ID} is not installed."),
    }
    Ok(())
}

/// The client a one-shot CLI parse uses.
pub(crate) fn client_for_cli() -> Result<PerceptionClient> {
    Store::for_user()?.client()
}

/// Lets a running Driver use an install or removal without a restart. With no
/// home directory nothing can be installed, and the SDK reports that itself.
pub(crate) fn register_client_resolver() {
    if let Ok(store) = Store::for_user() {
        cua_driver_sdk::configure_perception_client_resolver(Arc::new(store));
    }
}

/// The product home that holds the one installed bundle.
struct Store {
    home: PathBuf,
    worker: Option<PathBuf>,
}

impl Store {
    fn for_user() -> Result<Self> {
        Ok(Self {
            home: crate::bundle::app_paths()
                .package_home
                .context("no home directory for the perception bundle")?,
            worker: crate::env_vars::var_os(WORKER_OVERRIDE)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        })
    }

    fn bundle(&self) -> PathBuf {
        self.home.join("perception")
    }

    /// Where Drivers before `perception install` kept this bundle. Nothing
    /// reads it any more, and it holds hundreds of megabytes.
    fn superseded(&self) -> PathBuf {
        self.home.join("extensions").join(ID)
    }

    /// The bundle a parse would use, or `None` when nothing is installed. An
    /// overridden worker uses the models of the bundle it sits in, else those
    /// of the installed one.
    fn installed(&self) -> Result<Option<Bundle>> {
        let installed = self.bundle();
        let Some(worker) = &self.worker else {
            let exists = installed.symlink_metadata().is_ok();
            return exists.then(|| Bundle::open(&installed)).transpose();
        };
        let worker = std::path::absolute(worker)?;
        ensure!(
            worker.is_file(),
            "{WORKER_OVERRIDE} names no file: {}",
            worker.display()
        );
        let root = worker
            .parent()
            .and_then(Path::parent)
            .filter(|root| root.join(MANIFEST).is_file())
            .unwrap_or(&installed);
        let bundle = Bundle::open(root).with_context(|| {
            format!("{WORKER_OVERRIDE} needs the models and runtime of an installed bundle")
        })?;
        Ok(Some(Bundle { worker, ..bundle }))
    }

    fn client(&self) -> Result<PerceptionClient> {
        match self.installed()? {
            Some(bundle) => bundle.client(),
            None => Ok(PerceptionClient::unavailable()),
        }
    }

    fn install(&self, source: &Source) -> Result<Bundle> {
        let staging = Staging::new(&self.home)?;
        let staged = staging.path.join("bundle");
        create_private_dir(&staged)?;
        let archive_sha256 = match source {
            Source::Release(version) => {
                let archive = staging.path.join("archive.tar.gz");
                let release = download(version, &archive)?;
                extract(&archive, &staged)?;
                Some(release.archive_sha256)
            }
            Source::Local(path) if path.is_dir() => {
                copy_tree(path, &staged)?;
                None
            }
            Source::Local(path) => {
                extract(path, &staged)?;
                Some(sha256_file(path)?)
            }
        };
        let kind = match source {
            Source::Release(_) => "release",
            Source::Local(_) => "local",
        };
        let record = json!({ "source": kind, "archive_sha256": archive_sha256 });
        fs::write(staged.join(RECORD), record.to_string())?;
        Bundle::open(&staged)?;
        swap(&staged, &self.bundle(), &staging.path.join("previous"))?;
        if let Err(error) = remove_tree(&self.superseded()) {
            eprintln!("warning: {error:#}");
        }
        Bundle::open(&self.bundle())
    }

    /// Returns whether a bundle was installed.
    fn remove(&self) -> Result<bool> {
        let bundle = self.bundle();
        let installed = bundle.symlink_metadata().is_ok();
        if installed || self.superseded().exists() {
            let staging = Staging::new(&self.home)?;
            if installed {
                // Renamed first: a parse never sees a half-deleted bundle.
                fs::rename(&bundle, staging.path.join("previous"))
                    .with_context(|| format!("remove {}", bundle.display()))?;
            }
            remove_tree(&self.superseded())?;
        }
        Ok(installed)
    }
}

impl PerceptionClientResolver for Store {
    /// Changes whenever an install, removal or worker rebuild changes what
    /// [`Self::installed`] returns, without reading any file.
    fn fingerprint(&self) -> String {
        let bundle = self.bundle();
        let manifest = bundle.join(MANIFEST);
        [Some(&bundle), Some(&manifest), self.worker.as_ref()]
            .into_iter()
            .flatten()
            .map(|path| match path.symlink_metadata() {
                Ok(metadata) => format!(
                    "{:?}/{:?}/{};",
                    metadata.created().ok(),
                    metadata.modified().ok(),
                    metadata.len()
                ),
                Err(error) => format!("{:?};", error.kind()),
            })
            .collect()
    }

    fn resolve(&self) -> PerceptionClient {
        self.client().unwrap_or_else(|error| {
            tracing::warn!("the installed {ID} bundle is unusable: {error:#}");
            PerceptionClient::unavailable()
        })
    }
}

/// The private work directory of one install or removal. It holds the lock
/// that keeps a second command out, and deletes its contents when dropped.
struct Staging {
    path: PathBuf,
    _lock: File,
}

impl Staging {
    fn new(home: &Path) -> Result<Self> {
        create_private_dir(home)?;
        let lock = File::create(home.join("perception.lock"))?;
        lock.try_lock()
            .map_err(|error| anyhow!("another perception install or remove is running: {error}"))?;
        let path = home.join(".perception-staging");
        remove_tree(&path)?;
        create_private_dir(&path)?;
        Ok(Self { path, _lock: lock })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // A leftover is removed by the next install or remove.
        let _ = remove_tree(&self.path);
    }
}

/// Puts `staged` at `current`, or restores the bundle that was there. An
/// interruption between the renames leaves nothing installed, never a mix.
fn swap(staged: &Path, current: &Path, previous: &Path) -> Result<()> {
    let replaces = current.symlink_metadata().is_ok();
    if replaces {
        fs::rename(current, previous).with_context(|| format!("replace {}", current.display()))?;
    }
    fs::rename(staged, current)
        .or_else(|error| {
            if replaces {
                fs::rename(previous, current)?;
            }
            Err(error)
        })
        .with_context(|| format!("activate {}", current.display()))
}

#[derive(Debug, Deserialize)]
struct Manifest {
    id: String,
    version: String,
    driver_version: String,
    protocol_version: u32,
    target: String,
    entrypoint: String,
    license: String,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    path: String,
}

/// A bundle this Driver can run. The worker checks the model and runtime
/// digests itself before it loads them.
#[derive(Debug)]
struct Bundle {
    root: PathBuf,
    manifest: Manifest,
    worker: PathBuf,
    model_manifest: PathBuf,
    runtime: PathBuf,
}

impl Bundle {
    fn open(root: &Path) -> Result<Self> {
        let manifest: Manifest = read_json(&root.join(MANIFEST))?;
        ensure!(manifest.id == ID, "{:?} is not a {ID} bundle", manifest.id);
        ensure!(
            manifest.target == target(),
            "the bundle is for {}, this Driver needs {}",
            manifest.target,
            target()
        );
        ensure!(
            manifest.protocol_version == PROTOCOL_VERSION,
            "the bundle speaks worker protocol {}, this Driver speaks {PROTOCOL_VERSION}",
            manifest.protocol_version
        );
        Version::parse(&manifest.version).context("the bundle version is invalid")?;
        ensure!(
            driver_satisfies(&manifest.driver_version, env!("CARGO_PKG_VERSION"))?,
            "{ID} {} needs Cua Driver {}, this is {}",
            manifest.version,
            manifest.driver_version,
            env!("CARGO_PKG_VERSION")
        );
        let file = |relative: &str| {
            let path = root.join(safe_relative(relative)?);
            let regular = path.symlink_metadata().is_ok_and(|m| m.is_file());
            ensure!(regular, "the bundle has no file {relative}");
            Ok(path)
        };
        let mut models = manifest
            .files
            .iter()
            .filter(|file| file.path.rsplit('/').next() == Some(MODEL_MANIFEST));
        let (Some(model), None) = (models.next(), models.next()) else {
            bail!("the bundle must have exactly one {MODEL_MANIFEST}");
        };
        let contract: Value = read_json(&file(RUNTIME_CONTRACT)?)?;
        let runtime = contract["runtime"]["name"].as_str().unwrap_or_default();
        Ok(Self {
            root: root.to_owned(),
            worker: file(&manifest.entrypoint)?,
            model_manifest: file(&model.path)?,
            runtime: file(&format!("runtime/{runtime}"))?,
            manifest,
        })
    }

    fn client(&self) -> Result<PerceptionClient> {
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .with_context(|| format!("{} is not valid UTF-8", path.display()))
        };
        let version = self.manifest.version.as_str();
        let mut config = PerceptionWorkerConfig::installed_with_identity(&self.worker, ID, version);
        // The worker takes its artifacts first, then its identity.
        let artifacts = [
            "--manifest".to_owned(),
            text(&self.model_manifest)?,
            "--onnx-runtime-library".to_owned(),
            text(&self.runtime)?,
        ];
        config.args.splice(0..0, artifacts);
        PerceptionClient::new(config).map_err(|error| anyhow!(error.message))
    }

    fn status(&self) -> Value {
        let record: Value = read_json(&self.root.join(RECORD)).unwrap_or_default();
        json!({
            "installed": true,
            "version": self.manifest.version,
            "target": self.manifest.target,
            "license": self.manifest.license,
            "path": self.root,
            "worker": self.worker,
            "source": record["source"],
            "archive_sha256": record["archive_sha256"],
        })
    }

    fn describe(&self) -> String {
        format!(
            "{ID} {} in {}\nLicense: {}, see {}",
            self.manifest.version,
            self.root.display(),
            self.manifest.license,
            self.root.join("notices").display()
        )
    }
}

/// semver never lets a prerelease satisfy a plain comparator such as
/// `>=0.28.2`, so a nightly build is also checked by its base version.
fn driver_satisfies(requirement: &str, driver: &str) -> Result<bool> {
    let requirement = VersionReq::parse(requirement).context("the driver_version is invalid")?;
    let driver = Version::parse(driver)?;
    let base = Version::new(driver.major, driver.minor, driver.patch);
    Ok(requirement.matches(&driver) || requirement.matches(&base))
}

/// A release catalog. The signature covers the payload text exactly as sent.
#[derive(Deserialize)]
struct Catalog<'a> {
    #[serde(borrow)]
    payload: &'a serde_json::value::RawValue,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct Release {
    extension_id: String,
    version: String,
    target: String,
    archive_size: u64,
    archive_sha256: String,
}

/// The version is pinned by the caller, so a validly signed catalog for any
/// other release is refused here and no rollback or expiry state is needed.
fn verify_catalog(bytes: &[u8], version: &str, target: &str) -> Result<Release> {
    let catalog: Catalog = serde_json::from_slice(bytes).context("parse the release catalog")?;
    let payload = catalog.payload.get();
    let signature = base64::engine::general_purpose::STANDARD.decode(&catalog.signature)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, PUBLISHER_KEY)
        .verify(payload.as_bytes(), &signature)
        .map_err(|_| anyhow!("the release catalog is not signed by the Cua publisher key"))?;
    let release: Release = serde_json::from_str(payload).context("parse the release catalog")?;
    ensure!(
        release.extension_id == ID && release.version == version && release.target == target,
        "the signed catalog is for {} {} on {}",
        release.extension_id,
        release.version,
        release.target
    );
    Ok(release)
}

fn get(url: &str) -> Result<impl Read> {
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(Duration::from_secs(60 * 60)))
        .user_agent(concat!("cua-driver-rs/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let response = agent
        .get(url)
        .call()
        .with_context(|| format!("get {url}"))?;
    Ok(response.into_body().into_reader())
}

/// Downloads the signed `version` archive for this platform to `archive`.
fn download(version: &str, archive: &Path) -> Result<Release> {
    let target = target();
    let base = format!("{RELEASES}/{ID}-v{version}/{ID}-{version}-{target}");
    let mut catalog = Vec::new();
    get(&format!("{base}.catalog.json"))
        .with_context(|| format!("find {ID} {version} for {target}"))?
        .take(MAX_CATALOG_BYTES)
        .read_to_end(&mut catalog)?;
    let release = verify_catalog(&catalog, version, &target)?;
    let megabytes = release.archive_size / 1_000_000;
    eprintln!("Downloading {ID} {version} for {target} ({megabytes} MB)...");
    save_verified(get(&format!("{base}.tar.gz"))?, &release, archive)?;
    Ok(release)
}

fn save_verified(source: impl Read, release: &Release, archive: &Path) -> Result<()> {
    let mut source = source.take(release.archive_size.saturating_add(1));
    let size = io::copy(&mut source, &mut File::create_new(archive)?).context("download")?;
    ensure!(
        size == release.archive_size && sha256_file(archive)? == release.archive_sha256,
        "the downloaded archive does not match its signed catalog"
    );
    Ok(())
}

/// Unpacks a `.tar.gz` of regular files and directories into `into`, which
/// must be empty.
fn extract(archive: &Path, into: &Path) -> Result<()> {
    let file = File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(BufReader::new(file)));
    for entry in tar.entries()? {
        let mut entry = entry.context("read the archive")?;
        let name = String::from_utf8(entry.path_bytes().into_owned())?;
        let path = into.join(safe_relative(&name)?);
        match entry.header().entry_type() {
            tar::EntryType::Directory => create_private_dir(&path)?,
            tar::EntryType::Regular => {
                let executable = entry.header().mode()? & 0o111 != 0;
                write_file(&mut entry, &path, executable)?;
            }
            _ => bail!("archive entry {name:?} is not a regular file or directory"),
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, into: &Path) -> Result<()> {
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let path = into.join(entry.file_name());
        // Does not follow a symlink.
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            create_private_dir(&path)?;
            copy_tree(&entry.path(), &path)?;
        } else if metadata.is_file() {
            #[cfg(unix)]
            let executable = std::os::unix::fs::MetadataExt::mode(&metadata) & 0o111 != 0;
            #[cfg(not(unix))]
            let executable = false;
            write_file(&mut File::open(entry.path())?, &path, executable)?;
        } else {
            bail!(
                "{} is not a regular file or directory",
                entry.path().display()
            );
        }
    }
    Ok(())
}

/// `name` as a path that stays inside its bundle on every platform.
fn safe_relative(name: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) if !name.contains(['\\', ':', '\0']) => path.push(part),
            Component::CurDir => {}
            _ => bail!("unsafe bundle path {name:?}"),
        }
    }
    Ok(path)
}

/// Creates `path`, readable by its owner only. Never overwrites.
fn write_file(source: &mut impl Read, path: &Path, executable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, if executable { 0o700 } else { 0o600 });
    #[cfg(not(unix))]
    let _ = executable;
    let mut file = options
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    io::copy(source, &mut file).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog of the published release, as its workflow signed it.
    const PUBLISHED: &str = include_str!(
        "../tests/fixtures/perception/cua-perception-0.2.1-x86_64-unknown-linux-gnu.catalog.json"
    );
    const LINUX: &str = "x86_64-unknown-linux-gnu";

    fn store(home: &Path) -> Store {
        Store {
            home: home.to_owned(),
            worker: None,
        }
    }

    /// A bundle that [`Bundle::open`] accepts, outside any home.
    fn write_bundle(root: &Path, version: &str) {
        let files = [
            ("bin/worker", version),
            ("models/model-manifest.json", "{}"),
            ("runtime/library", "runtime"),
            (RUNTIME_CONTRACT, r#"{"runtime":{"name":"library"}}"#),
        ];
        let manifest = json!({
            "id": ID,
            "version": version,
            "driver_version": ">=0.0.1",
            "protocol_version": PROTOCOL_VERSION,
            "target": target(),
            "entrypoint": "bin/worker",
            "license": "MIT",
            "files": files.map(|(path, _)| json!({ "path": path })),
        });
        for (path, contents) in files.iter().chain([&(MANIFEST, &*manifest.to_string())]) {
            write_file(&mut contents.as_bytes(), &root.join(path), true).unwrap();
        }
    }

    fn write_archive(path: &Path, entries: &[(&str, tar::EntryType)]) {
        let gzip = flate2::write::GzEncoder::new(File::create(path).unwrap(), Default::default());
        let mut builder = tar::Builder::new(gzip);
        for (name, kind) in entries {
            let mut header = tar::Header::new_gnu();
            // Written directly: the builder itself refuses an unsafe name.
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(*kind);
            header.set_mode(0o600);
            header.set_size(0);
            header.set_link_name("target").unwrap();
            header.set_cksum();
            builder.append(&header, io::empty()).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn the_published_catalog_verifies_only_as_signed() {
        let release = verify_catalog(PUBLISHED.as_bytes(), DEFAULT_VERSION, LINUX).unwrap();
        assert_eq!(release.archive_size, 424_300_011);
        assert!(release.archive_sha256.starts_with("b4d76b626df9ce1a"));

        let tampered = PUBLISHED.replace("b4d76b626df9ce1a", "0000000000000000");
        let error = verify_catalog(tampered.as_bytes(), DEFAULT_VERSION, LINUX).unwrap_err();
        assert!(error.to_string().contains("not signed"), "{error}");
        // A genuine catalog cannot stand in for another version or platform.
        for (version, target) in [("0.2.2", LINUX), (DEFAULT_VERSION, "aarch64-apple-darwin")] {
            let error = verify_catalog(PUBLISHED.as_bytes(), version, target).unwrap_err();
            assert!(
                error.to_string().contains("signed catalog is for"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_download_must_match_its_signed_size_and_digest() {
        let home = tempfile::tempdir().unwrap();
        let release = Release {
            extension_id: ID.to_owned(),
            version: DEFAULT_VERSION.to_owned(),
            target: LINUX.to_owned(),
            archive_size: 5,
            archive_sha256: format!("{:x}", Sha256::digest("right")),
        };
        for (index, (body, matches)) in [("right", true), ("wrong", false), ("right!", false)]
            .into_iter()
            .enumerate()
        {
            let path = home.path().join(index.to_string());
            let saved = save_verified(body.as_bytes(), &release, &path);
            assert_eq!(saved.is_ok(), matches, "{body}");
        }
    }

    #[test]
    fn archives_hold_only_new_regular_files_inside_the_bundle() {
        use tar::EntryType::{Directory, Link, Regular, Symlink};
        let home = tempfile::tempdir().unwrap();
        let archive = home.path().join("bundle.tar.gz");
        let cases: &[(&[(&str, tar::EntryType)], bool)] = &[
            (
                &[("./", Directory), ("./a/", Directory), ("a/b", Regular)],
                true,
            ),
            (&[("../escape", Regular)], false),
            (&[("a/../../escape", Regular)], false),
            (&[("/escape", Regular)], false),
            (&[("C:escape", Regular)], false),
            (&[("a\\..\\escape", Regular)], false),
            (&[("link", Symlink)], false),
            (&[("link", Link)], false),
            (&[("twice", Regular), ("twice", Regular)], false),
        ];
        for (index, (entries, accepted)) in cases.iter().enumerate() {
            let into = home.path().join(format!("{index}/bundle"));
            create_private_dir(&into).unwrap();
            write_archive(&archive, entries);
            assert_eq!(extract(&archive, &into).is_ok(), *accepted, "{entries:?}");
            assert!(!home.path().join(format!("{index}/escape")).exists());
        }
    }

    #[test]
    fn a_failed_install_keeps_the_installed_bundle() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("source");
        let store = store(&home.path().join("home"));
        assert!(!store.client().unwrap().is_available());
        assert!(!store.remove().unwrap());
        assert!(!store.home.exists(), "a no-op removal creates nothing");
        create_private_dir(&store.superseded()).unwrap();

        write_bundle(&source, "1.0.0");
        let before = store.fingerprint();
        store.install(&Source::Local(source.clone())).unwrap();
        assert_ne!(store.fingerprint(), before);
        assert!(!store.superseded().exists());

        fs::write(source.join(MANIFEST), "{}").unwrap();
        store.install(&Source::Local(source.clone())).unwrap_err();
        let kept = store.installed().unwrap().unwrap();
        assert_eq!(kept.status()["version"], "1.0.0");
        assert_eq!(kept.status()["source"], "local");

        fs::remove_dir_all(&source).unwrap();
        write_bundle(&source, "1.1.0");
        let lock = Staging::new(&store.home).unwrap();
        let busy = store.install(&Source::Local(source.clone())).unwrap_err();
        assert!(busy.to_string().contains("is running"), "{busy}");
        drop(lock);
        let updated = store.install(&Source::Local(source)).unwrap();
        assert_eq!(updated.manifest.version, "1.1.0");
        assert_eq!(fs::read_to_string(&updated.worker).unwrap(), "1.1.0");

        assert!(store.client().unwrap().is_available());
        assert!(store.remove().unwrap());
        assert!(!store.client().unwrap().is_available());
        let left: Vec<_> = fs::read_dir(&store.home).unwrap().flatten().collect();
        assert_eq!(
            left.len(),
            2,
            "only the lock and `extensions` stay: {left:?}"
        );
    }

    #[test]
    fn an_overridden_worker_uses_its_own_or_the_installed_models() {
        let home = tempfile::tempdir().unwrap();
        let built = home.path().join("built");
        write_bundle(&built, "2.0.0");
        let mut store = store(&home.path().join("home"));
        store.worker = Some(built.join("bin/worker"));
        let bundle = store.installed().unwrap().unwrap();
        assert_eq!(
            bundle.model_manifest,
            built.join("models/model-manifest.json")
        );

        let loose = home.path().join("loose-worker");
        fs::write(&loose, "worker").unwrap();
        store.worker = Some(loose.clone());
        store.installed().unwrap_err();
        store.install(&Source::Local(built)).unwrap();
        let bundle = store.installed().unwrap().unwrap();
        assert_eq!(bundle.worker, loose);
        assert_eq!(bundle.root, store.bundle());
    }

    #[test]
    fn a_nightly_driver_satisfies_its_base_version() {
        assert!(driver_satisfies(">=0.28.2", "0.86.0").unwrap());
        assert!(driver_satisfies(">=0.28.2", "0.86.0-nightly.1").unwrap());
        assert!(!driver_satisfies(">=0.87.0", "0.86.0").unwrap());
    }

    #[test]
    fn arguments_name_one_command() {
        let parse = |args: &[&str]| {
            parse_args(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        let release = |version: &str| Command::Install(Source::Release(version.to_owned()));
        assert_eq!(parse(&["install"]).unwrap(), release(DEFAULT_VERSION));
        assert_eq!(parse(&["install", "1.2.3"]).unwrap(), release("1.2.3"));
        for invalid in [
            &["install", "bundle.tar.gz"][..],
            &["install", "--local"],
            &["install", "--catalog", "x"],
            &["status", "--bogus"],
            &["remove", "cua-perception"],
        ] {
            parse(invalid).unwrap_err();
        }
    }
}
