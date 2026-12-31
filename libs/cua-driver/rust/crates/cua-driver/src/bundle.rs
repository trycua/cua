// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Installed-product identity.
//!
//! Release and source builds deliberately use different executable/app names.
//! Deriving the channel from the canonical executable path keeps every runtime
//! entry point (MCP proxy, daemon, status, autostart) in the same namespace
//! without a mutable "active version" switch.

use std::path::Path;

use cua_driver_core::paths::{AppPaths, LOCAL_NAMESPACE, RELEASE_NAMESPACE};

pub const RELEASE_CLI_NAME: &str = "cua-driver";
pub const LOCAL_CLI_NAME: &str = "cua-driver-local";

#[cfg(target_os = "macos")]
pub const RELEASE_APP_NAME: &str = "CuaDriver";
#[cfg(target_os = "macos")]
pub const LOCAL_APP_NAME: &str = "CuaDriverLocal";
#[cfg(target_os = "macos")]
pub const RELEASE_BUNDLE_ID: &str = "com.trycua.driver";
#[cfg(target_os = "macos")]
pub const LOCAL_BUNDLE_ID: &str = "com.trycua.driver.local";

pub(crate) fn path_is_local(path: &Path) -> bool {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    file_name == LOCAL_CLI_NAME
        || file_name == format!("{LOCAL_CLI_NAME}.exe")
        || path
            .components()
            .any(|component| component.as_os_str().to_str() == Some("CuaDriverLocal.app"))
}

/// Whether this process is the explicitly-installed source-build product.
pub fn is_local_installation() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok())
        .is_some_and(|path| path_is_local(&path))
}

pub fn cli_name() -> &'static str {
    if is_local_installation() {
        LOCAL_CLI_NAME
    } else {
        RELEASE_CLI_NAME
    }
}

pub fn state_namespace() -> &'static str {
    if is_local_installation() {
        LOCAL_NAMESPACE
    } else {
        RELEASE_NAMESPACE
    }
}

/// This installation's per-user locations.
pub fn app_paths() -> AppPaths {
    AppPaths::from_env(state_namespace(), &crate::env_vars::var_os)
}

#[cfg(target_os = "windows")]
pub fn autostart_task_name() -> &'static str {
    if is_local_installation() {
        "cua-driver-local-serve"
    } else {
        "cua-driver-serve"
    }
}

#[cfg(target_os = "macos")]
pub fn app_name() -> &'static str {
    if is_local_installation() {
        LOCAL_APP_NAME
    } else {
        RELEASE_APP_NAME
    }
}

#[cfg(target_os = "macos")]
pub fn app_bundle_path() -> String {
    let name = app_name();
    let installed = format!("/Applications/{name}.app");
    let executable = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    resolve_app_bundle_path(Path::new(&installed), executable.as_deref(), name)
        .to_string_lossy()
        .into_owned()
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn resolve_app_bundle_path(
    installed: &Path,
    executable: Option<&Path>,
    app_name: &str,
) -> std::path::PathBuf {
    // Keep even broken symlinks visible to doctor's app bundle probe.
    let fallback = match (installed.symlink_metadata(), executable) {
        (Err(err), Some(exe)) if err.kind() == std::io::ErrorKind::NotFound => {
            crate::duplicate_copies::enclosing_app_bundle(exe, app_name)
        }
        _ => None,
    };
    fallback.unwrap_or_else(|| installed.to_owned())
}

#[cfg(target_os = "macos")]
pub fn bundle_id() -> &'static str {
    if is_local_installation() {
        LOCAL_BUNDLE_ID
    } else {
        RELEASE_BUNDLE_ID
    }
}

/// A bundled daemon already has its stable TCC responsibility identity and
/// must not disclaim it during startup.
#[cfg(target_os = "macos")]
pub fn is_executable_inside_cuadriver_app() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok())
        .is_some_and(|path| {
            path.to_str().is_some_and(|path| {
                path.contains("/CuaDriver.app/Contents/MacOS/")
                    || path.contains("/CuaDriverLocal.app/Contents/MacOS/")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_identity_requires_the_explicit_local_product_name() {
        assert!(path_is_local(Path::new(
            "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local"
        )));
        assert!(path_is_local(Path::new(
            "/dev/.cua-driver-local/cua-driver-local.exe"
        )));
        assert!(!path_is_local(Path::new(
            "/Applications/CuaDriver.app/Contents/MacOS/cua-driver"
        )));
        assert!(!path_is_local(Path::new("/tmp/cua-driver-local-test")));
    }

    #[cfg(unix)]
    #[test]
    fn installed_bundle_wins_even_if_it_is_a_symlink_or_broken_link() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("CuaDriver.app");
        let exe = dir
            .path()
            .join("other/CuaDriver.app/Contents/MacOS/cua-driver");
        let resolve = || resolve_app_bundle_path(&installed, Some(&exe), "CuaDriver");

        std::fs::create_dir(&installed).unwrap();
        assert_eq!(resolve(), installed);

        std::fs::remove_dir(&installed).unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &installed).unwrap();
        assert_eq!(resolve(), installed);

        std::fs::remove_dir(&target).unwrap();
        assert_eq!(resolve(), installed);
    }

    #[cfg(unix)]
    #[test]
    fn missing_install_uses_the_executables_own_bundle() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["CuaDriver", "CuaDriverLocal"] {
            let installed = dir.path().join(format!("Applications/{name}.app"));
            let bundle = dir.path().join(format!("{name}.app"));
            let exe = bundle.join("Contents/MacOS/cua-driver");
            assert_eq!(
                resolve_app_bundle_path(&installed, Some(&exe), name),
                bundle
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn missing_install_keeps_the_standard_path_without_a_matching_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("Applications/CuaDriver.app");
        for path in [
            "CuaDriverLocal.app/Contents/MacOS/cua-driver",
            "Cua Spaces.app/Contents/Helpers/cua-driver",
            "CuaDriver.app/Contents/Helpers/cua-driver",
        ] {
            let exe = dir.path().join(path);
            assert_eq!(
                resolve_app_bundle_path(&installed, Some(&exe), "CuaDriver"),
                installed
            );
        }
        assert_eq!(
            resolve_app_bundle_path(&installed, None, "CuaDriver"),
            installed
        );
    }
}
