// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The exact filesystem boundary the Linux and macOS sandboxes enforce.

use std::path::{Component, Path, PathBuf};

use cua_driver_contract::VisualParseError;

use super::{containment_error, os_detail, ContainmentLimits};

/// The exact, canonical, symlink-free filesystem boundary handed to a platform
/// sandbox. Directory roots are canonical and executable entries are exact
/// canonical files.
pub(super) struct FilesystemBoundary {
    /// Directories the worker may read from.
    pub(super) readable: Vec<PathBuf>,
    /// Directories the worker may write to.
    pub(super) writable: Vec<PathBuf>,
    /// Exact files the worker may execute or map as executable code.
    pub(super) executables: Vec<PathBuf>,
}

/// A worker launch whose paths are the canonical names its sandbox contains.
/// This is load-bearing on macOS, where `/var` is a symlink to `/private/var`
/// and Seatbelt evaluates the path used by `exec`.
pub(super) struct ResolvedLaunch {
    pub(super) executable: PathBuf,
    pub(super) args: Vec<String>,
    pub(super) working_directory: PathBuf,
    pub(super) boundary: FilesystemBoundary,
}

impl ResolvedLaunch {
    pub(super) fn new(
        executable: &Path,
        args: &[String],
        working_directory: &Path,
        limits: &ContainmentLimits,
    ) -> Result<Self, VisualParseError> {
        let boundary = filesystem_boundary(executable, args, working_directory, limits)?;
        let args = args
            .iter()
            .map(|argument| {
                let path = Path::new(argument);
                if path.is_absolute() && path.symlink_metadata().is_ok() {
                    std::fs::canonicalize(path)
                        .map(|path| path.display().to_string())
                        .map_err(|cause| {
                            containment_error(
                                "failed to resolve a perception worker argument for launch",
                                os_detail(&cause),
                            )
                        })
                } else {
                    Ok(argument.clone())
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            executable: canonical_file(executable)?,
            args,
            working_directory: canonical_directory(working_directory)?,
            boundary,
        })
    }
}

/// Derive the worker's filesystem boundary from its launch configuration.
///
/// Read roots come from the worker executable, every absolute path argument
/// (the model manifest and the inference runtime library are passed this way)
/// and the private working directory. Nothing else is readable, so the caller's
/// home directory, credential stores, browser profiles, desktop IPC sockets and
/// the temporary root all stay outside the sandbox.
fn filesystem_boundary(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    limits: &ContainmentLimits,
) -> Result<FilesystemBoundary, VisualParseError> {
    let working_directory = canonical_directory(working_directory)?;
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut writable = vec![working_directory.clone()];
    let mut readable = vec![working_directory, derived_read_root(executable)?];
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut executables = vec![canonical_file(executable)?];

    for argument in args {
        let path = Path::new(argument);
        // A configured path that does not exist cannot be a launch or inference
        // input, so it never widens the sandbox.
        if path.is_absolute() && path.symlink_metadata().is_ok() {
            readable.push(derived_read_root(path)?);
        }
    }
    #[cfg(not(test))]
    let _ = limits;
    #[cfg(test)]
    {
        for path in &limits.additional_readable_paths {
            readable.push(canonical_directory(path)?);
        }
        for path in &limits.additional_executable_paths {
            executables.push(canonical_file(path)?);
        }
        for path in &limits.additional_writable_paths {
            let path = canonical_directory(path)?;
            readable.push(path.clone());
            writable.push(path);
        }
    }

    Ok(FilesystemBoundary {
        readable: collapse_roots(readable),
        writable: collapse_roots(writable),
        executables,
    })
}

fn canonical_file(path: &Path) -> Result<PathBuf, VisualParseError> {
    let path = std::fs::canonicalize(path).map_err(|cause| {
        containment_error(
            "failed to resolve a perception worker executable",
            os_detail(&cause),
        )
    })?;
    if !path.is_file() {
        return Err(containment_error(
            "a perception worker executable is not a file",
            None,
        ));
    }
    Ok(path)
}

/// Resolve `path` to the exact directory the worker needs, rejecting a root
/// that would widen the sandbox beyond the worker's own installation.
fn derived_read_root(path: &Path) -> Result<PathBuf, VisualParseError> {
    let resolved = std::fs::canonicalize(path).map_err(|cause| {
        containment_error(
            "failed to resolve a perception worker path for the read sandbox",
            os_detail(&cause),
        )
    })?;
    let root = if resolved.is_dir() {
        resolved
    } else {
        resolved
            .parent()
            .ok_or_else(|| {
                containment_error(
                    "a perception worker path has no directory for the read sandbox",
                    None,
                )
            })?
            .to_path_buf()
    };
    reject_broad_read_root(&root)?;
    Ok(root)
}

/// A derived read root must be specific to the worker installation. A shared
/// system directory, a home directory or a filesystem root would hand the
/// worker unrelated user data, so those are refused rather than silently
/// widening the sandbox.
fn reject_broad_read_root(path: &Path) -> Result<(), VisualParseError> {
    let named = path
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let parent_is_home_root = path.parent().is_some_and(|parent| {
        matches!(
            parent.to_str(),
            Some(
                "/Users"
                    | "/home"
                    | "/private/Users"
                    | "/var/folders"
                    | "/private/var/folders"
                    | "/root"
            )
        ) || parent
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Users"))
    });
    let is_home = home_directory().is_some_and(|home| home == path);
    let denied = BROAD_READ_ROOTS
        .iter()
        .any(|entry| path.as_os_str().eq_ignore_ascii_case(*entry));
    if named < 2 || parent_is_home_root || is_home || denied {
        return Err(containment_error(
            "a perception worker path resolves to a directory too broad to grant the worker",
            None,
        ));
    }
    Ok(())
}

/// Shared directories that must never become a worker read root even though
/// they are deep enough to pass the component check.
const BROAD_READ_ROOTS: &[&str] = &[
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib64",
    "/usr/libexec",
    "/usr/local",
    "/usr/share",
    "/var/tmp",
    "/var/folders",
    "/private/tmp",
    "/private/var",
    "/System/Library",
    "/Library/Keychains",
    "/Library/Application Support",
    "/etc/ssl",
];

fn home_directory() -> Option<PathBuf> {
    std::fs::canonicalize(std::env::var_os("HOME")?).ok()
}

fn canonical_directory(path: &Path) -> Result<PathBuf, VisualParseError> {
    let resolved = std::fs::canonicalize(path).map_err(|cause| {
        containment_error(
            "failed to resolve a perception worker sandbox directory",
            os_detail(&cause),
        )
    })?;
    if !resolved.is_dir() {
        return Err(containment_error(
            "a perception worker sandbox path is not a directory",
            None,
        ));
    }
    Ok(resolved)
}

/// Drop duplicates and any root already covered by an ancestor, so a platform
/// installs the smallest equivalent rule set.
fn collapse_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort();
    roots.dedup();
    let mut collapsed: Vec<PathBuf> = Vec::with_capacity(roots.len());
    for root in roots {
        if collapsed.iter().any(|kept| root.starts_with(kept)) {
            continue;
        }
        collapsed.push(root);
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broad_directories_are_refused_as_worker_read_roots() {
        for candidate in [
            "/",
            "/usr",
            "/tmp",
            "/etc",
            "/usr/lib",
            "/usr/local",
            "/Users/someone",
            "/home/someone",
            "/private/var",
            "/System/Library",
        ] {
            assert!(
                reject_broad_read_root(Path::new(candidate)).is_err(),
                "{candidate} was accepted as a worker read root"
            );
        }
        for candidate in [
            "/opt/cua/perception/bin",
            "/Users/someone/.cua-driver/perception/bin",
            "/tmp/.tmpA1b2c3",
        ] {
            assert!(
                reject_broad_read_root(Path::new(candidate)).is_ok(),
                "{candidate} was refused as a worker read root"
            );
        }
    }

    #[test]
    fn collapsed_roots_drop_paths_an_ancestor_already_covers() {
        let collapsed = collapse_roots(vec![
            PathBuf::from("/opt/cua/models"),
            PathBuf::from("/opt/cua"),
            PathBuf::from("/opt/cua"),
            PathBuf::from("/opt/cuativity"),
        ]);
        assert_eq!(
            collapsed,
            vec![PathBuf::from("/opt/cua"), PathBuf::from("/opt/cuativity")]
        );
    }

    #[test]
    fn the_worker_bundle_and_model_paths_become_the_only_derived_read_roots() {
        let bundle = tempfile::Builder::new()
            .prefix("cua-perception-bundle-")
            .tempdir()
            .unwrap();
        let working = tempfile::Builder::new()
            .prefix("cua-perception-work-")
            .tempdir()
            .unwrap();
        let executable = bundle.path().join("bin");
        std::fs::create_dir(&executable).unwrap();
        let executable = executable.join("worker");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        let models = bundle.path().join("models");
        std::fs::create_dir(&models).unwrap();
        let manifest = models.join("manifest.json");
        std::fs::write(&manifest, b"{}").unwrap();

        let boundary = filesystem_boundary(
            &executable,
            &[
                "--manifest".to_owned(),
                manifest.display().to_string(),
                "--threads".to_owned(),
                "2".to_owned(),
            ],
            working.path(),
            &ContainmentLimits::default(),
        )
        .unwrap();

        let canonical_models = std::fs::canonicalize(&models).unwrap();
        let canonical_bin = std::fs::canonicalize(executable.parent().unwrap()).unwrap();
        let canonical_working = std::fs::canonicalize(working.path()).unwrap();
        assert!(boundary.readable.contains(&canonical_models));
        assert!(boundary.readable.contains(&canonical_bin));
        assert!(boundary.readable.contains(&canonical_working));
        assert_eq!(boundary.writable, vec![canonical_working]);
        // The caller's home directory and the temporary root are never granted.
        assert!(!boundary
            .readable
            .iter()
            .any(|root| root == Path::new("/tmp")
                || root == Path::new("/private/tmp")
                || home_directory().is_some_and(|home| *root == home)));
    }
}
