// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Helpers for the persisted `~/.cua-driver/config.json` file that the
//! shared `set_config` / `get_config` tools read and write.

use serde_json::{Map, Value};
use std::{
    fs::File,
    io::{self, Write as _},
    path::Path,
};

/// Held while the file is edited. It sits beside the file, which is replaced
/// on every write and so cannot carry the lock itself.
const LOCK: &str = ".config.lock";

/// Canonical `~/.cua-driver/config.json` path matching what the shared
/// `set_config` tools write to. Returns `None` when neither `HOME` nor
/// `USERPROFILE` is set (sandboxed CI).
pub fn default_config_path() -> Option<std::path::PathBuf> {
    crate::paths::AppPaths::for_namespace(crate::paths::RELEASE_NAMESPACE).config_file
}

/// Read a single key from `~/.cua-driver/config.json` as a raw JSON value,
/// returning `None` when the file is missing/malformed or the key is absent.
/// Used by the `DriverConfig::load` to rehydrate the
/// in-memory `DriverConfig` at process startup so `set_config` writes survive
/// across stateless `cua-driver call` invocations.
pub fn read_config_value(key: &str) -> Option<serde_json::Value> {
    let path = default_config_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get(key).cloned()
}

/// Edit `~/.cua-driver/config.json`. See [`update_at`].
pub fn update(edit: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let path = default_config_path().ok_or_else(|| "$HOME is not set".to_string())?;
    update_at(&path, edit)
}

/// Edit the settings saved in `path`, keeping every key `edit` leaves alone.
///
/// The daemon and the CLI both save here, so the read and the write happen
/// under one lock file, and the new contents replace the old in one step. A
/// file that is not a JSON object is refused and left as it is, since saving
/// over it would drop whatever the user has in it.
pub fn update_at(path: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    save(path, edit).map_err(|error| format!("could not update {}: {error}", path.display()))
}

fn save(path: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> io::Result<()> {
    let home = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(home)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(LOCK))?;
    lock.lock()?;

    // Replace the file a link names, not the link.
    let target = path.canonicalize().unwrap_or_else(|_| {
        std::fs::read_link(path).map_or_else(|_| path.to_owned(), |link| home.join(link))
    });
    let (text, permissions) = match File::open(&target) {
        Ok(file) => {
            let permissions = file.metadata()?.permissions();
            if permissions.readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the file is read-only",
                ));
            }
            (io::read_to_string(file)?, Some(permissions))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (String::new(), None),
        Err(error) => return Err(error),
    };
    let mut config = if text.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(&text)?
    };
    edit(&mut config);

    let folder = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(&serde_json::to_vec_pretty(&config)?)?;
    if let Some(permissions) = permissions {
        file.as_file().set_permissions(permissions)?;
    }
    file.as_file().sync_all()?;
    file.persist(&target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(path: &Path, key: &str, value: Value) -> Result<(), String> {
        update_at(path, |config| {
            config.insert(key.into(), value);
        })
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn an_update_creates_the_file_and_keeps_other_keys() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("new").join("config.json");
        set(&path, "a", json!(1)).unwrap();
        set(&path, "b", json!(2)).unwrap();
        assert_eq!(read(&path), json!({"a": 1, "b": 2}));

        std::fs::write(&path, "").unwrap();
        set(&path, "c", json!(3)).unwrap();
        assert_eq!(read(&path), json!({"c": 3}));
    }

    #[test]
    fn a_file_that_is_not_an_object_is_refused_and_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.json");
        for text in ["{\"telemetry_enabled\": false,}", "[1]", "\"text\"", "7"] {
            std::fs::write(&path, text).unwrap();
            assert!(set(&path, "a", json!(1)).is_err(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::write(&path, b"{\"name\": \"\xff\"}").unwrap();
        assert!(set(&path, "a", json!(1)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"name\": \"\xff\"}");
    }

    #[cfg(unix)]
    #[test]
    fn an_update_keeps_a_link_and_the_permissions_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (path, real) = (home.path().join("config.json"), home.path().join("real"));
        std::os::unix::fs::symlink("real", &path).unwrap();
        set(&path, "a", json!(1)).unwrap();
        let mode = |mode| std::fs::set_permissions(&real, PermissionsExt::from_mode(mode)).unwrap();
        mode(0o640);
        set(&path, "b", json!(2)).unwrap();
        assert!(path.symlink_metadata().unwrap().is_symlink());
        assert_eq!(read(&real), json!({"a": 1, "b": 2}));
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o640);

        mode(0o440);
        assert!(set(&path, "c", json!(3)).is_err());
        assert_eq!(read(&real), json!({"a": 1, "b": 2}));
    }
}
