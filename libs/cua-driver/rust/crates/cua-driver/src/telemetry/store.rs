// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Telemetry files on disk: the config switch, the installation ID, markers
//! and locks. Nothing here follows a symlink or opens a special file.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use super::{debug_log, ENV_TELEMETRY_HOME};

pub(super) const HOME_SUBDIRECTORY: &str = ".cua-driver";
pub(super) const LEGACY_HOME_SUBDIRECTORY: &str = ".cua-driver-rs";
const CONFIG_FILE_NAME: &str = "config.json";
const CONFIG_ENABLED_KEY: &str = "telemetry_enabled";
pub(super) const TELEMETRY_ID_FILE_NAME: &str = ".telemetry_id";
pub(super) const TELEMETRY_IDENTITY_LOCK_FILE_NAME: &str = ".telemetry_identity.lock";
const TELEMETRY_LIFECYCLE_LOCK_FILE_NAME: &str = ".telemetry_lifecycle.lock";
pub(super) const TELEMETRY_RETRY_AFTER_FILE_NAME: &str = ".telemetry_retry_after";
pub(super) const TELEMETRY_INSTALL_CHANNEL_FILE_NAME: &str = ".telemetry_install_channel";
pub(super) const INSTALLATION_RECORDED_FILE_NAME: &str = ".installation_recorded";
const RELEASE_RECORDED_DIRECTORY: &str = ".release_installed";
pub(super) const ROLLUP_FILE_NAME: &str = "telemetry_rollup.json";
pub(super) const ROLLUP_LOCK_FILE_NAME: &str = ".telemetry_rollup.lock";

#[derive(Clone, Debug)]
pub(super) struct InstallationIdentity {
    pub id: String,
    pub persisted: bool,
}

pub(super) fn telemetry_home_dir() -> Option<PathBuf> {
    crate::bundle::app_paths().telemetry_dir
}

/// The home released builds used before `.cua-driver`. Neither an explicit
/// telemetry home nor a local build ever had one.
fn legacy_home_dir() -> Option<PathBuf> {
    if crate::env_vars::var_os(ENV_TELEMETRY_HOME).is_some()
        || crate::bundle::is_local_installation()
    {
        return None;
    }
    Some(
        crate::bundle::app_paths()
            .user_home?
            .join(LEGACY_HOME_SUBDIRECTORY),
    )
}

pub(super) fn marker_path(name: &str) -> Option<PathBuf> {
    telemetry_home_dir().map(|home| home.join(name))
}

pub(super) fn release_marker_path_in(home: &Path, version: &str) -> PathBuf {
    let safe: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(80)
        .collect();
    home.join(RELEASE_RECORDED_DIRECTORY).join(safe)
}

pub(super) fn release_marker_path(version: &str) -> Option<PathBuf> {
    telemetry_home_dir().map(|home| release_marker_path_in(&home, version))
}

fn read_config() -> Value {
    marker_path(CONFIG_FILE_NAME)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| serde_json::from_str(&json).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

pub(super) fn persisted_enabled() -> Option<bool> {
    read_config()[CONFIG_ENABLED_KEY].as_bool()
}

pub(super) fn set_enabled(enabled: bool) -> Result<(), String> {
    let path = marker_path(CONFIG_FILE_NAME).ok_or("home directory is unavailable")?;
    let mut config = read_config();
    config[CONFIG_ENABLED_KEY] = enabled.into();
    write_json_atomic(&path, &config)
}

pub(super) fn reset_id() -> Result<(), String> {
    match telemetry_home_dir() {
        Some(home) => reset_id_in_homes(&home, legacy_home_dir().as_deref()),
        None => Ok(()),
    }
}

pub(super) fn reset_id_in_homes(home: &Path, legacy: Option<&Path>) -> Result<(), String> {
    let _locks = [
        (TELEMETRY_LIFECYCLE_LOCK_FILE_NAME, "lifecycle"),
        (TELEMETRY_IDENTITY_LOCK_FILE_NAME, "identity"),
        (ROLLUP_LOCK_FILE_NAME, "rollup"),
    ]
    .into_iter()
    .map(|(name, what)| lock_file(home, name, what))
    .collect::<Result<Vec<_>, _>>()?;
    for home in std::iter::once(home).chain(legacy) {
        for name in [
            TELEMETRY_ID_FILE_NAME,
            INSTALLATION_RECORDED_FILE_NAME,
            TELEMETRY_RETRY_AFTER_FILE_NAME,
            TELEMETRY_INSTALL_CHANNEL_FILE_NAME,
            ROLLUP_FILE_NAME,
        ] {
            remove_file_if_exists(&home.join(name))?;
        }
        let releases = home.join(RELEASE_RECORDED_DIRECTORY);
        if releases.exists() {
            std::fs::remove_dir_all(&releases)
                .map_err(|error| format!("failed to remove {}: {error}", releases.display()))?;
        }
    }
    Ok(())
}

/// Options that never follow a symlink, never block on a FIFO, and create
/// private files.
fn private_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

fn is_regular_file(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.file_type().is_file()
}

/// Read a whole state file of at most `limit` bytes; `None` when it is absent.
pub(super) fn read_private_file(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read as _;
    let file = match private_open_options().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to open {}: {error}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect {}: {error}", path.display()))?;
    if !is_regular_file(&metadata) {
        return Err(format!(
            "refusing to read non-regular path {}",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "refusing to read {}: larger than {limit} bytes",
            path.display()
        ));
    }
    Ok(Some(bytes))
}

fn require_regular_or_absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if is_regular_file(&metadata) => Ok(()),
        Ok(_) => Err(format!(
            "refusing to write telemetry file at non-regular path {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to inspect {}: {error}", path.display())),
    }
}

pub(super) fn write_json_atomic<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
) -> Result<(), String> {
    let parent = path.parent().ok_or("invalid config path")?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    require_regular_or_absent(path)?;
    let json = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let mut file = private_open_options()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("failed to create {}: {error}", temporary.display()))?;
    let written = file.write_all(&json).and_then(|()| file.flush());
    drop(file);
    let result = written
        .map_err(|error| format!("failed to write {}: {error}", temporary.display()))
        .and_then(|()| {
            require_regular_or_absent(path)?;
            #[cfg(windows)]
            remove_file_if_exists(path)?;
            std::fs::rename(&temporary, path)
                .map_err(|error| format!("failed to replace {}: {error}", path.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(super) fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("failed to remove {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(super) fn write_marker(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, "1")
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

pub(super) fn open_lock_file(home: &Path, name: &str) -> Result<File, String> {
    std::fs::create_dir_all(home)
        .map_err(|error| format!("failed to create {}: {error}", home.display()))?;
    let path = home.join(name);
    #[cfg(windows)]
    require_regular_or_absent(&path)?;
    let file = private_open_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("failed to open telemetry state lock: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect telemetry state lock: {error}"))?;
    if !is_regular_file(&metadata) {
        return Err(format!(
            "refusing to use non-regular telemetry state lock {}",
            path.display()
        ));
    }
    Ok(file)
}

/// Wait for a telemetry lock. It is held until the returned file drops.
fn lock_file(home: &Path, name: &str, what: &str) -> Result<File, String> {
    let lock = open_lock_file(home, name)?;
    lock.lock()
        .map_err(|error| format!("failed to lock telemetry {what}: {error}"))?;
    Ok(lock)
}

pub(super) fn try_lifecycle_lock(home: &Path) -> Option<File> {
    let file = open_lock_file(home, TELEMETRY_LIFECYCLE_LOCK_FILE_NAME)
        .map_err(|error| debug_log(format_args!("lifecycle lock unavailable: {error}")))
        .ok()?;
    match file.try_lock() {
        Ok(()) => return Some(file),
        Err(TryLockError::WouldBlock) => {
            debug_log(format_args!("lifecycle registration already in progress"));
        }
        Err(TryLockError::Error(error)) => {
            debug_log(format_args!("failed to lock telemetry lifecycle: {error}"));
        }
    }
    None
}

fn migrate_legacy_telemetry_home() {
    let Some(legacy) = legacy_home_dir().filter(|legacy| legacy.is_dir()) else {
        return;
    };
    let current = legacy.with_file_name(HOME_SUBDIRECTORY);
    let Ok(_lock) = lock_file(&current, TELEMETRY_IDENTITY_LOCK_FILE_NAME, "identity") else {
        return;
    };
    for name in [TELEMETRY_ID_FILE_NAME, INSTALLATION_RECORDED_FILE_NAME] {
        let source = legacy.join(name);
        let destination = current.join(name);
        if source.exists() && !destination.exists() {
            let _ = std::fs::rename(&source, &destination);
        }
    }
    let _ = std::fs::remove_dir(&legacy);
}

pub(super) fn read_install_id() -> Option<String> {
    migrate_legacy_telemetry_home();
    read_install_id_path(&marker_path(TELEMETRY_ID_FILE_NAME)?)
}

fn read_install_id_path(path: &Path) -> Option<String> {
    let value = std::fs::read_to_string(path).ok()?;
    let id = value.trim();
    uuid::Uuid::parse_str(id).is_ok().then(|| id.to_owned())
}

pub(super) fn get_or_create_install_id() -> Option<InstallationIdentity> {
    let id = match read_install_id() {
        Some(id) => id,
        None => {
            let path = marker_path(TELEMETRY_ID_FILE_NAME)?;
            persist_install_id_if_absent(&path, &uuid::Uuid::new_v4().to_string())
                .map_err(|error| {
                    debug_log(format_args!("installation identity unavailable: {error}"));
                })
                .ok()?
        }
    };
    Some(InstallationIdentity {
        id,
        persisted: true,
    })
}

pub(super) fn persist_install_id_if_absent(path: &Path, candidate: &str) -> Result<String, String> {
    let home = path.parent().ok_or("invalid telemetry identity path")?;
    let _lock = lock_file(home, TELEMETRY_IDENTITY_LOCK_FILE_NAME, "identity")?;
    if let Some(id) = read_install_id_path(path) {
        return Ok(id);
    }

    let temporary = home.join(format!(".telemetry-id-{}.tmp", uuid::Uuid::new_v4()));
    let persist = || -> std::io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(candidate.as_bytes())?;
        file.sync_data()?;
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        std::fs::rename(&temporary, path)
    };
    persist().map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("failed to persist telemetry identity: {error}")
    })?;
    Ok(candidate.to_owned())
}
