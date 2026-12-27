// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether the installed app is a real `.app` directory. macOS TCC (Screen
//! Recording above all) and LaunchServices do not reliably attribute one that
//! is a symlink.

use super::Probe;
use serde_json::json;
use std::path::{Path, PathBuf};

const LABEL: &str = "app bundle";

/// Probes for the installed bundle at `active`, and for the running one when
/// this is another `{app_name}.app` that is itself a symlink.
pub fn app_bundle_probes(
    active: &Path,
    running_executable: Option<&Path>,
    app_name: &str,
    cli_name: &str,
) -> Vec<Probe> {
    let running = running_executable
        .and_then(|executable| enclosing_app_bundle(executable, app_name))
        .filter(|bundle| bundle != active && bundle.is_symlink());
    std::iter::once(app_bundle_probe(active, cli_name))
        .chain(running.map(|bundle| symlinked_bundle_probe(&bundle, active, cli_name)))
        .collect()
}

fn app_bundle_probe(active: &Path, cli_name: &str) -> Probe {
    let shown = active.display();
    let path = active.to_string_lossy();
    let metadata = match std::fs::symlink_metadata(active) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Probe::ok(LABEL, format!("{shown} not present"))
                .with_data(json!({ "path": path, "exists": false, "is_symlink": false }));
        }
        Err(error) => {
            return Probe::warn(LABEL, format!("could not inspect {shown}: {error}")).with_data(
                json!({ "path": path, "is_symlink": false, "error": error.to_string() }),
            );
        }
    };
    if metadata.is_symlink() {
        return symlinked_bundle_probe(active, active, cli_name);
    }
    if metadata.is_dir() {
        return Probe::ok(LABEL, format!("{shown} (bundle directory)"))
            .with_data(json!({ "path": path, "exists": true, "is_symlink": false }));
    }
    Probe::warn(LABEL, format!("{shown} is not a bundle directory"))
        .with_detail(format!(
            "macOS requires a real `.app` bundle directory at {shown} for reliable TCC \
             permissions (including Screen Recording) and LaunchServices registration.\n\
             Stop the daemon (`{cli_name} stop`), remove {shown}, install a real copy of the app \
             bundle there, and restart the daemon."
        ))
        .with_data(json!({ "path": path, "exists": true, "is_symlink": false, "is_dir": false }))
}

fn symlinked_bundle_probe(bundle: &Path, install_path: &Path, cli_name: &str) -> Probe {
    let target = std::fs::read_link(bundle).ok();
    let resolved = std::fs::canonicalize(bundle).ok();
    let exists = bundle.exists();
    let (link, install) = (bundle.display(), install_path.display());
    let arrow = target
        .as_ref()
        .map(|target| format!(" -> {}", target.display()))
        .unwrap_or_default();
    let broken = if exists { "" } else { " (broken link)" };
    let resolves_to = resolved
        .as_ref()
        .filter(|resolved| target.as_ref() != Some(resolved))
        .map(|resolved| format!("resolves to: {}\n", resolved.display()))
        .unwrap_or_default();
    Probe::warn(LABEL, format!("{link} is a symlink{arrow}{broken}"))
        .with_detail(format!(
            "{resolves_to}\
             macOS TCC Screen Recording does not reliably attribute symlinked `.app` bundles \
             (even when Accessibility appears granted or the app is toggled on in System \
             Settings).\n\
             Replace the symlink with a real copy installed at {install}:\n\
             1. Stop the daemon: `{cli_name} stop`\n\
             2. Remove the symlink (no trailing slash): `rm {link}`\n\
             3. Install a real copy of the app bundle at {install}\n\
             4. Re-grant Screen Recording if needed, then restart the daemon (`{cli_name} stop`, \
             then `{cli_name} permissions status`)"
        ))
        .with_data(json!({
            "path": bundle.to_string_lossy(),
            "install_path": install_path.to_string_lossy(),
            "is_symlink": true,
            "target": target.as_deref().map(Path::to_string_lossy),
            "resolved": resolved.as_deref().map(Path::to_string_lossy),
            "exists": exists,
        }))
}

/// The `{app_name}.app` whose `Contents/MacOS` holds `executable`, without
/// resolving symlinks.
fn enclosing_app_bundle(executable: &Path, app_name: &str) -> Option<PathBuf> {
    let bundle = executable.ancestors().nth(3)?;
    (executable.parent()?.ends_with("Contents/MacOS")
        && bundle.file_name()? == format!("{app_name}.app").as_str())
    .then(|| bundle.to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    #[test]
    fn app_bundle_probe_accepts_real_directory_and_absent_path() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("Applications/CuaDriver.app");
        let absent = app_bundle_probe(&missing, "cua-driver");
        assert_eq!(absent.status, Status::Ok);
        assert!(absent.message.contains("not present"));
        assert_eq!(absent.data.as_ref().unwrap()["exists"], false);
        assert_eq!(absent.data.as_ref().unwrap()["is_symlink"], false);

        std::fs::create_dir_all(&missing).unwrap();
        let real = app_bundle_probe(&missing, "cua-driver");
        assert_eq!(real.status, Status::Ok);
        assert!(real.message.contains("(bundle directory)"));
        assert_eq!(real.data.as_ref().unwrap()["exists"], true);
        assert_eq!(real.data.as_ref().unwrap()["is_symlink"], false);
    }

    #[test]
    fn app_bundle_probe_warns_on_symlinked_bundle_with_remediation() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("vendor/CuaDriver.app");
        std::fs::create_dir_all(&target).unwrap();
        let apps = root.path().join("Applications");
        std::fs::create_dir_all(&apps).unwrap();
        let link = apps.join("CuaDriver.app");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let probe = app_bundle_probe(&link, "cua-driver");
        assert_eq!(probe.label, "app bundle");
        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.contains("is a symlink ->"));
        assert!(probe.message.contains(&target.display().to_string()));
        assert!(!probe.message.contains("broken link"));
        let detail = probe.detail.as_deref().unwrap();
        assert!(detail.contains("Screen Recording"));
        assert!(detail.contains("`cua-driver stop`"));
        assert!(detail.contains(&format!("`rm {}`", link.display())));
        assert!(detail.contains(&format!(
            "real copy of the app bundle at {}",
            link.display()
        )));
        assert!(detail.contains("restart the daemon"));
        let data = probe.data.as_ref().unwrap();
        assert_eq!(data["is_symlink"], true);
        assert_eq!(data["exists"], true);
        assert_eq!(data["target"], target.to_string_lossy().as_ref());
    }

    #[test]
    fn app_bundle_probe_handles_relative_broken_and_non_directory_bundles() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("opt/CuaDriver.app");
        std::fs::create_dir_all(&real).unwrap();
        let apps = root.path().join("Applications");
        std::fs::create_dir_all(&apps).unwrap();

        let rel_link = apps.join("RelCuaDriver.app");
        std::os::unix::fs::symlink(Path::new("../opt/CuaDriver.app"), &rel_link).unwrap();
        let rel_probe = app_bundle_probe(&rel_link, "cua-driver");
        assert_eq!(rel_probe.status, Status::Warn);
        assert!(rel_probe.message.contains("-> ../opt/CuaDriver.app"));
        let canonical_real = std::fs::canonicalize(&real).unwrap();
        assert!(rel_probe
            .detail
            .as_deref()
            .unwrap()
            .contains(&format!("resolves to: {}", canonical_real.display())));

        let broken_link = apps.join("BrokenCuaDriver.app");
        std::os::unix::fs::symlink(Path::new("../missing/CuaDriver.app"), &broken_link).unwrap();
        let broken_probe = app_bundle_probe(&broken_link, "cua-driver");
        assert_eq!(broken_probe.status, Status::Warn);
        assert!(broken_probe.message.contains("(broken link)"));
        assert_eq!(broken_probe.data.as_ref().unwrap()["exists"], false);
        assert!(broken_probe.data.as_ref().unwrap()["resolved"].is_null());

        let regular_file = apps.join("FileCuaDriver.app");
        std::fs::write(&regular_file, b"not a bundle").unwrap();
        let file_probe = app_bundle_probe(&regular_file, "cua-driver");
        assert_eq!(file_probe.status, Status::Warn);
        assert!(file_probe.message.contains("is not a bundle directory"));
        assert_eq!(file_probe.data.as_ref().unwrap()["is_dir"], false);
    }

    #[test]
    fn app_bundle_probes_flags_separate_symlinked_running_bundle_without_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("Applications");
        let active = apps.join("CuaDriver.app");
        std::fs::create_dir_all(&active).unwrap();

        let alt_real = root.path().join("staged/CuaDriver.app/Contents/MacOS");
        std::fs::create_dir_all(&alt_real).unwrap();
        let alt_link = root.path().join("run/CuaDriver.app");
        std::fs::create_dir_all(alt_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &alt_link).unwrap();
        let running_exe = alt_link.join("Contents/MacOS/cua-driver");

        let probes = app_bundle_probes(&active, Some(&running_exe), "CuaDriver", "cua-driver");
        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].status, Status::Ok);
        assert_eq!(probes[1].status, Status::Warn);
        assert!(probes[1].message.contains(&alt_link.display().to_string()));
        assert!(probes[1]
            .detail
            .as_deref()
            .unwrap()
            .contains(&format!("installed at {}", active.display())));

        // Unrelated embedded host bundle name is ignored.
        let host_link = root.path().join("run/OtherHost.app");
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &host_link).unwrap();
        let host_exe = host_link.join("Contents/MacOS/cua-driver");
        let host_probes = app_bundle_probes(&active, Some(&host_exe), "CuaDriver", "cua-driver");
        assert_eq!(host_probes.len(), 1);
        assert_eq!(host_probes[0].status, Status::Ok);

        // When active itself is the symlink and running_exe is inside it, emit only one probe.
        let self_link = apps.join("CuaDriverLocal.app");
        std::os::unix::fs::symlink(root.path().join("staged/CuaDriver.app"), &self_link).unwrap();
        let self_exe = self_link.join("Contents/MacOS/cua-driver-local");
        let self_probes = app_bundle_probes(
            &self_link,
            Some(&self_exe),
            "CuaDriverLocal",
            "cua-driver-local",
        );
        assert_eq!(self_probes.len(), 1);
        assert_eq!(self_probes[0].status, Status::Warn);
        assert!(self_probes[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("`cua-driver-local stop`"));
    }
}
