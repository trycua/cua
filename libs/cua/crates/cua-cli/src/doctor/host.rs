//! Host, image and cross checks of `cua doctor`.

use std::sync::Arc;
use std::time::Duration;

use cua_sdk::{Cua, RuntimeCheckStatus};
use cua_spacesd_client::diagnose::{Check, Report, Severity, Status};

/// This host's architecture, OCI spelling.
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "amd64",
    }
}

/// The guest runtime (`GetCapabilities` spelling) a sandbox runtime type
/// maps to.
pub fn expected_runtime(runtime_type: &str) -> Option<&'static str> {
    Some(match runtime_type.to_ascii_lowercase().as_str() {
        "runc" | "container" | "docker" | "podman" => "container",
        "gvisor" | "runsc" => "gvisor",
        "qemu" | "vm" => "qemu",
        "kubevirt" => "kubevirt",
        "lume" => "lume",
        _ => return None,
    })
}

/// Which runtime-doctor backend a sandbox runtime depends on.
fn backend_for(runtime_type: &str) -> Option<&'static str> {
    Some(match expected_runtime(runtime_type)? {
        "container" | "gvisor" => "container",
        "qemu" => "qemu",
        "lume" => "lume",
        _ => return None,
    })
}

fn with_severity(mut check: Check, required: bool) -> Check {
    check.severity = if required {
        Severity::Required
    } else {
        Severity::Info
    };
    check
}

/// Host checks: the runtime doctor's backends, gVisor, acceleration,
/// emulation and image cache space. Required only for what the target
/// sandbox's runtime needs.
/// The user defaults (`cua config`): each effective value and where it
/// comes from, informational. A value that does not parse fails (every
/// create would).
pub fn defaults_checks() -> Vec<Check> {
    use cua_sandbox_core::settings::Settings;
    let settings = match Settings::load() {
        Ok(s) => s,
        Err(e) => {
            return vec![with_severity(
                Check::new("host.defaults", Status::Fail, e.to_string())
                    .fix("fix or remove it: `cua config unset <key>`"),
                true,
            )];
        }
    };
    defaults_checks_for(&settings)
}

fn defaults_checks_for(settings: &cua_sandbox_core::settings::Settings) -> Vec<Check> {
    let mut checks = Vec::new();
    for e in settings.list() {
        let id = format!("host.defaults.{}", e.key.name.replace('.', "_"));
        // Empty built-in paths mean no override, not an invalid program path.
        let valid = if !e.source.is_user_set() && e.value.is_empty() {
            Ok(String::new())
        } else {
            cua_sandbox_core::settings::normalize(e.key, &e.value)
        };
        let check = match valid {
            Ok(_) => Check::new(
                &id,
                Status::Pass,
                format!("{} = {} ({})", e.key.name, e.value, e.source),
            ),
            Err(err) => {
                Check::new(&id, Status::Fail, format!("{err} ({})", e.source)).fix(format!(
                    "`cua config set {} <value>` or unset {}",
                    e.key.name, e.key.env
                ))
            }
        };
        let failed = check.status == Status::Fail;
        checks.push(with_severity(check, failed));
    }
    checks
}

/// `host.service`: how this machine's host service (`cua host setup`)
/// runs, informational. On a Mac it says whether it is the Cua Spaces
/// app's own login item or the old LaunchAgent, and warns when both
/// are there or the app is gone. `None` when the machine is not
/// set up for access.
pub fn host_service_check(s: &cua_host::HostStatus) -> Option<Check> {
    if !s.configured {
        return None;
    }
    let state = if s.service.running {
        "running"
    } else if s.service.installed {
        "installed, not running"
    } else {
        "not installed"
    };
    let check = match s.service.kind.as_str() {
        "app-helper" if !s.helper_available => Check::new(
            "host.service",
            Status::Warn,
            "the host service is set up to run inside the Cua Spaces app, but the app is not installed",
        )
        .fix("install Cua Spaces again, or `cua host setup --runner launchd`"),
        "app-helper" if s.legacy_service => Check::new(
            "host.service",
            Status::Warn,
            format!("the Cua Spaces app's login item ({state}), and the old LaunchAgent is still there"),
        )
        .fix("`cua host migrate` removes the old LaunchAgent"),
        "app-helper" => Check::new(
            "host.service",
            Status::Pass,
            format!("the Cua Spaces app's login item ({state})"),
        ),
        "launchd" if s.helper_available => Check::new(
            "host.service",
            Status::Pass,
            format!("LaunchAgent com.trycua.spacesd.host ({state}); the Cua Spaces app can run it instead"),
        )
        .fix("`cua host migrate` (macOS then asks once for Screen Recording and Accessibility)"),
        kind => Check::new("host.service", Status::Pass, format!("{kind} ({state})")),
    };
    // systemd stops a user's services at their last logout unless linger is
    // on: a headless computer then drops off after the ssh session closes.
    let check = match (&s.service_warning, check.status) {
        (Some(_), Status::Pass) => Check::new(
            "host.service",
            Status::Warn,
            format!(
                "{} ({state}), but it stops when the last login session ends",
                s.service.kind
            ),
        )
        .fix(s.service_warning.clone().unwrap_or_default()),
        _ => check,
    };
    Some(with_severity(check, false))
}

pub async fn host_checks(cua: &Arc<Cua>, runtime_type: Option<&str>, arch: &str) -> Vec<Check> {
    let mut checks = defaults_checks();
    if let Ok(Ok(status)) = tokio::time::timeout(
        Duration::from_secs(15),
        cua_host::Host::new(crate::util::cua_home()).status(),
    )
    .await
        && let Some(check) = host_service_check(&status)
    {
        checks.push(check);
    }
    let needed = runtime_type.and_then(backend_for);
    let report = match tokio::time::timeout(Duration::from_secs(60), cua.local().doctor()).await {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => {
            checks.push(with_severity(
                Check::new(
                    "host.runtime",
                    Status::Fail,
                    format!("runtime doctor failed: {error}"),
                ),
                needed.is_some(),
            ));
            return checks;
        }
        Err(_) => {
            checks.push(with_severity(
                Check::new("host.runtime", Status::Fail, "runtime doctor timed out"),
                needed.is_some(),
            ));
            return checks;
        }
    };
    for c in &report.checks {
        let id = format!("host.runtime.{}", c.name);
        let required = needed == Some(c.name.as_str());
        // A backend the target does not use is informational: missing is
        // a skip, not a warning (warnings fail --strict).
        let (status, reason) = match (c.status, required) {
            (RuntimeCheckStatus::Ok, _) => (Status::Pass, None),
            (RuntimeCheckStatus::Installable, true) => (Status::Warn, None),
            (RuntimeCheckStatus::Error, true) => (Status::Fail, None),
            _ => (Status::Skip, Some("not_applicable")),
        };
        let mut check = Check::new(
            &id,
            status,
            format!(
                "{}{}",
                c.detail,
                c.version
                    .as_ref()
                    .map(|v| format!(" ({v})"))
                    .unwrap_or_default()
            ),
        )
        .fix("`cua runtime setup` provisions local runtimes");
        if let Some(reason) = reason {
            check = check.skip_reason(reason);
        }
        checks.push(with_severity(check, required));
    }
    let vmm: serde_json::Value = serde_json::from_str(&report.report_json).unwrap_or_default();
    let gvisor = vmm["container"]["gvisor"].as_bool().unwrap_or(false);
    let wants_gvisor = runtime_type.and_then(expected_runtime) == Some("gvisor");
    checks.push(with_severity(
        Check::new(
            "host.gvisor",
            if gvisor {
                Status::Pass
            } else if wants_gvisor {
                Status::Fail
            } else {
                Status::Skip
            },
            if gvisor {
                "runsc is registered with the container engine".to_owned()
            } else {
                format!(
                    "runsc is not registered ({})",
                    vmm["container"]["gvisor_provisioning"]
                        .as_str()
                        .unwrap_or("no provisioning path")
                )
            },
        ),
        wants_gvisor,
    ));
    if gvisor && vmm["container"]["gvisor_allow_suid"].as_bool() == Some(false) {
        checks.push(with_severity(
            Check::new(
                "host.gvisor_setuid",
                Status::Warn,
                "runsc is registered without --allow-suid: the Space user cannot sudo or mount FUSE",
            )
            .fix("`sudo runsc install -- --allow-suid && sudo systemctl restart docker` (Colima: add `runtimeArgs: [--allow-suid]` under docker.runtimes.runsc and `colima restart`)"),
            wants_gvisor,
        ));
    }
    if gvisor && vmm["container"]["gvisor_keeps_files"].as_bool() == Some(false) {
        checks.push(with_severity(
            Check::new(
                "host.gvisor_files",
                Status::Warn,
                "runsc is registered without --overlay2=none: a stopped container Space starts with an empty root filesystem (its files, /tmp and ~ are gone)",
            )
            .fix("`sudo runsc install -- --allow-suid --overlay2=none --host-uds=create && sudo systemctl restart docker` (Colima: add those `runtimeArgs` under docker.runtimes.runsc and `colima restart`); keep files you need on a Cua Volume meanwhile"),
            wants_gvisor,
        ));
    }
    let qemu_arch = if arch == "arm64" { "aarch64" } else { "x86_64" };
    let accel = vmm["host"]["accel"][qemu_arch]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let wants_vm = runtime_type.and_then(expected_runtime) == Some("qemu");
    if !accel.is_empty() {
        checks.push(with_severity(
            Check::new(
                "host.accel",
                if accel == "tcg" { Status::Warn } else { Status::Pass },
                format!("QEMU would use {accel} for {arch} guests"),
            )
            .fix("TCG is emulation: VMs are 10x slower; use a host with KVM (Linux) or HVF (macOS, native arch)"),
            wants_vm,
        ));
    }
    if arch != host_arch() {
        let fatal = wants_gvisor;
        checks.push(with_severity(
            Check::new(
                "host.emulation",
                if fatal { Status::Fail } else { Status::Warn },
                format!(
                    "{arch} guests on this {} host run emulated{}",
                    host_arch(),
                    if fatal {
                        "; gVisor (runsc) cannot run emulated binaries"
                    } else {
                        " (slow)"
                    }
                ),
            ),
            fatal,
        ));
    }
    {
        // The cua home (`$CUA_HOME`, else `~/.cua`), or the nearest existing
        // parent when it does not exist yet.
        let path = cua_daemon::cua_home();
        let dir = std::iter::successors(Some(path.as_path()), |p| p.parent())
            .find(|p| p.is_dir())
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();
        if let Some(free) = free_bytes(&dir) {
            let gib = free as f64 / (1024.0 * 1024.0 * 1024.0);
            checks.push(with_severity(
                Check::new(
                    "host.disk",
                    if gib >= 10.0 {
                        Status::Pass
                    } else {
                        Status::Warn
                    },
                    format!(
                        "{gib:.1} GiB free under {} (images and disks live there)",
                        dir.display()
                    ),
                )
                .fix("free space or move the image cache; a VM disk alone is ~20 GiB"),
                false,
            ));
        }
    }
    checks.extend(host_sharing_checks());
    checks.push(local_network_check(&report.checks, &vmm).await);
    checks
}

/// `host.local_network`: on a Mac that runs macOS VMs (lume answers, or
/// it provides Spaces), the daemon's own probe from its runtime doctor
/// report (it talks to the VMs, under its own app's grant), else one
/// bounded connect from this process for a daemon that predates it.
async fn local_network_check(
    runtime: &[cua_sdk::RuntimeCheck],
    report_json: &serde_json::Value,
) -> Check {
    use super::local_network as ln;
    let os = std::env::consts::OS;
    let lume = runtime
        .iter()
        .any(|c| c.name == "lume" && c.status == RuntimeCheckStatus::Ok);
    let provides = os == "macos"
        && matches!(
            cua_host::Host::new(cua_daemon::cua_home()).config(),
            Ok(Some(c)) if c.provide_spaces
        );
    let macos_vms = lume || provides;
    let probe = if os == "macos" && macos_vms {
        match ln::from_daemon(report_json) {
            Some(p) => Some(p),
            None => Some(ln::from_this_process().await),
        }
    } else {
        None
    };
    ln::check(os, macos_vms, probe)
}

/// This machine's `cua host` readiness: a GUI (Aqua) session for the
/// LaunchAgent `cua host setup` installs, and (when it shares its own
/// desktop) the macOS permissions cua-spacesd needs. Nothing here grants
/// or opens anything. Informational: `cua doctor` mainly diagnoses a
/// sandbox's runtime, not whether this machine can host Spaces, so a
/// failure here does not fail `--strict`. Only runs when this machine is
/// actually set up as a host (`cua host setup`); otherwise there is
/// nothing to check.
fn host_sharing_checks() -> Vec<Check> {
    use cua_host::preflight::{self, SessionProbe as _};
    if std::env::consts::OS != "macos" {
        return Vec::new();
    }
    let Ok(Some(config)) = cua_host::Host::new(cua_daemon::cua_home()).config() else {
        return Vec::new();
    };
    let probe = preflight::SystemProbe;
    let mut checks = Vec::new();
    let gui = probe.gui_session(preflight::current_uid());
    checks.push(with_severity(
        Check::new(
            "host.gui_session",
            if gui { Status::Pass } else { Status::Fail },
            if gui {
                "a GUI (Aqua) session is active; cua-spacesd's LaunchAgent can run".to_owned()
            } else {
                "no GUI (Aqua) session; cua-spacesd's LaunchAgent cannot start".to_owned()
            },
        )
        .fix(
            "log in at the console once, or turn on automatic login (System Settings > Users \
             & Groups > Login Options > Automatic login), then `cua host setup` again",
        ),
        false,
    ));
    // Not readable from here (macOS answers only the process it asks), so
    // a reminder with exactly what to allow, not a pass or a failure.
    if let Some(hint) =
        cua_host::local_network_hint("macos", config.provide_spaces, &config.driver_bin)
    {
        checks.push(with_severity(
            Check::new(
                format!("host.permissions.{}", hint.id),
                Status::Warn,
                hint.instructions.clone(),
            )
            .fix(format!("open {}", hint.settings_url)),
            false,
        ));
    }
    if config.share_desktop
        && let Some((sr, ax)) = probe.permission_status(&config.driver_bin)
    {
        for hint in cua_host::permission_hints("macos", &config.driver_bin) {
            let granted = match hint.id.as_str() {
                "screen-recording" => sr,
                "accessibility" => ax,
                _ => continue,
            };
            checks.push(with_severity(
                Check::new(
                    format!("host.permissions.{}", hint.id),
                    if granted { Status::Pass } else { Status::Warn },
                    if granted {
                        format!("{} is granted", hint.title)
                    } else {
                        hint.instructions.clone()
                    },
                )
                .fix(format!("open {}", hint.settings_url)),
                false,
            ));
        }
    }
    checks
}

#[cfg(unix)]
fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed out-struct, valid C string.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

#[cfg(not(unix))]
fn free_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}

/// Image checks: resolve the reference, then compare the registry's facts
/// with the guest's report.
pub async fn image_checks(
    image: &str,
    arch: &str,
    runtime_type: Option<&str>,
    guest: &Report,
) -> Vec<Check> {
    let backend = runtime_type
        .and_then(|r| cua_image::Backend::parse(r).ok())
        .unwrap_or(cua_image::Backend::Auto);
    let resolved = match tokio::time::timeout(
        Duration::from_secs(60),
        cua_image::resolve(image, backend, arch),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(error)) => {
            return vec![with_severity(
                Check::new("image.resolve", Status::Fail, format!("{image}: {error}")),
                true,
            )];
        }
        Err(_) => {
            return vec![with_severity(
                Check::new(
                    "image.resolve",
                    Status::Fail,
                    format!("{image}: resolve timed out"),
                ),
                true,
            )];
        }
    };
    compare_image(&resolved, guest)
}

/// The comparisons behind [`image_checks`] (pure, for tests).
pub fn compare_image(resolved: &cua_image::ResolvedImage, guest: &Report) -> Vec<Check> {
    let mut checks = vec![with_severity(
        Check::new(
            "image.resolve",
            Status::Pass,
            format!(
                "{} -> {} ({} {}, {})",
                resolved.reference,
                resolved.pinned_ref,
                resolved.os,
                resolved.variant.as_str(),
                resolved.arch.clone().unwrap_or_default()
            ),
        )
        .fact("digest", &resolved.digest)
        .fact("variant", resolved.variant.as_str())
        .fact("spacesd_annotation", format!("{:?}", resolved.spacesd)),
        true,
    )];
    let answered = guest.spacesd.is_some();
    if let Some(claims) = resolved.spacesd {
        let ok = claims == answered;
        checks.push(with_severity(
            Check::new(
                "cross.spacesd",
                super::verdict(ok),
                format!(
                    "registry says ai.cua.spacesd={claims}; a cua-spacesd {}",
                    if answered { "answers" } else { "does not answer" }
                ),
            )
            .fix(if claims {
                "the image claims cua-spacesd but none answers: check the service (cua-spacesd doctor in the guest) or the label"
            } else {
                "the label is wrong: images must be labelled from what was built (cua-image-manifest check-labels)"
            }),
            true,
        ));
    }
    if !guest.image.variant.is_empty() {
        checks.push(with_severity(
            Check::new(
                "cross.variant",
                super::verdict(guest.image.variant == resolved.variant.as_str()),
                format!(
                    "registry variant {}, the guest's manifest says {}",
                    resolved.variant.as_str(),
                    guest.image.variant
                ),
            ),
            true,
        ));
    }
    if !guest.image.os.is_empty() && !resolved.os.is_empty() {
        checks.push(with_severity(
            Check::new(
                "cross.os",
                super::verdict(guest.image.os == resolved.os),
                format!("registry os {}, guest {}", resolved.os, guest.image.os),
            ),
            true,
        ));
    }
    checks
}

/// The sandbox's runtime against what the guest detects.
pub fn cross_runtime(runtime_type: &str, guest: &Report) -> Vec<Check> {
    let (Some(want), got) = (
        expected_runtime(runtime_type),
        guest.environment.runtime.as_str(),
    ) else {
        return Vec::new();
    };
    if got.is_empty() {
        return Vec::new();
    }
    vec![with_severity(
        Check::new(
            "cross.runtime",
            super::verdict(want == got),
            format!("sandbox runtime {runtime_type}, the guest detects {got}"),
        ),
        true,
    )]
}

#[cfg(test)]
mod host_service_tests {
    use super::*;

    fn status(kind: &str, helper: bool, legacy: bool) -> cua_host::HostStatus {
        cua_host::HostStatus {
            configured: true,
            service: cua_host::ServiceState {
                installed: true,
                running: true,
                kind: kind.into(),
                detail: String::new(),
            },
            helper_available: helper,
            legacy_service: legacy,
            ..Default::default()
        }
    }

    #[test]
    fn the_host_service_check_names_the_helper_and_warns_about_two() {
        assert!(host_service_check(&cua_host::HostStatus::default()).is_none());
        let c = host_service_check(&status("app-helper", true, false)).unwrap();
        assert_eq!(c.status, Status::Pass);
        assert!(
            c.message.contains("Cua Spaces app's login item"),
            "{}",
            c.message
        );
        let c = host_service_check(&status("app-helper", true, true)).unwrap();
        assert_eq!(c.status, Status::Warn);
        assert!(c.remediation.contains("cua host migrate"));
        let c = host_service_check(&status("app-helper", false, false)).unwrap();
        assert_eq!(c.status, Status::Warn);
        let c = host_service_check(&status("launchd", true, true)).unwrap();
        assert_eq!(c.status, Status::Pass);
        assert!(c.remediation.contains("cua host migrate"));
        let c = host_service_check(&status("systemd", false, false)).unwrap();
        assert_eq!(c.message, "systemd (running)");
        // Linger off: a Warn that names the one fix.
        let mut s = status("systemd", false, false);
        s.service_warning = Some(cua_host::service::linger_warning("ana"));
        let c = host_service_check(&s).unwrap();
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("last login session"), "{}", c.message);
        assert!(c.remediation.contains("sudo loginctl enable-linger ana"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_sandbox_core::settings::{self, Settings, Source};
    use cua_spacesd_client::diagnose::{Image, Spacesd};

    #[test]
    fn unset_runtime_paths_pass_defaults_checks() {
        let home = tempfile::tempdir().unwrap();
        let settings = Settings::load_with(home.path().join("config.toml"), |_| None).unwrap();
        let checks = defaults_checks_for(&settings);
        for kind in settings::RUNTIME_KINDS {
            let key = settings::key(&format!("runtime.{kind}_path")).unwrap();
            let entry = settings.entry(key);
            assert_eq!(entry.source, Source::Default);
            assert_eq!(entry.value, "");
            let id = format!("host.defaults.runtime_{kind}_path");
            let check = checks.iter().find(|c| c.id == id).unwrap();
            assert_eq!(check.status, Status::Pass, "{check:?}");
            assert_eq!(check.severity, Severity::Info);
        }
        assert!(
            checks.iter().all(|c| c.status == Status::Pass),
            "{checks:?}"
        );
    }

    #[test]
    fn explicit_runtime_paths_are_still_validated() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.toml");
        let absolute = home.path().join("runtime").display().to_string();
        for kind in settings::RUNTIME_KINDS {
            let key = settings::key(&format!("runtime.{kind}_path")).unwrap();
            for value in ["relative-runtime", absolute.as_str()] {
                for from_env in [false, true] {
                    std::fs::write(
                        &config,
                        if from_env {
                            String::new()
                        } else {
                            format!("[runtime]\n{kind}_path = '{value}'\n")
                        },
                    )
                    .unwrap();
                    let settings = Settings::load_with(&config, |env| {
                        (from_env && env == key.env).then(|| value.to_string())
                    })
                    .unwrap();
                    let checks = defaults_checks_for(&settings);
                    let id = format!("host.defaults.runtime_{kind}_path");
                    let check = checks.iter().find(|c| c.id == id).unwrap();
                    if value == "relative-runtime" {
                        assert_eq!(check.status, Status::Fail, "{check:?}");
                        assert_eq!(check.severity, Severity::Required);
                        assert!(
                            check
                                .message
                                .contains("expected the full path of a program"),
                            "{check:?}"
                        );
                    } else {
                        assert_eq!(check.status, Status::Pass, "{check:?}");
                        assert_eq!(check.severity, Severity::Info);
                    }
                }
            }
        }
    }

    fn resolved(spacesd: Option<bool>) -> cua_image::ResolvedImage {
        cua_image::ResolvedImage {
            reference: "ghcr.io/trycua/linux:24.04".into(),
            variant_ref: "ghcr.io/trycua/linux:24.04".into(),
            pinned_ref: "ghcr.io/trycua/linux@sha256:ab".into(),
            digest: "sha256:ab".into(),
            variant: cua_image::Variant::Rootfs,
            arch: Some("arm64".into()),
            architectures: vec!["arm64".into()],
            emulated: false,
            os: "linux".into(),
            spacesd,
            layers: vec![],
        }
    }

    fn guest(answering: bool, variant: &str) -> Report {
        Report {
            spacesd: answering.then(|| Spacesd {
                version: "0.1.0".into(),
                ..Default::default()
            }),
            image: Image {
                variant: variant.into(),
                os: "linux".into(),
                ..Default::default()
            },
            ..Report::default()
        }
    }

    #[test]
    fn a_mislabelled_image_fails_the_cross_check() {
        let checks = compare_image(&resolved(Some(false)), &guest(true, "rootfs"));
        let c = checks.iter().find(|c| c.id == "cross.spacesd").unwrap();
        assert_eq!(c.status, Status::Fail);
        assert_eq!(c.severity, Severity::Required);
        let ok = compare_image(&resolved(Some(true)), &guest(true, "rootfs"));
        assert!(ok.iter().all(|c| c.status == Status::Pass), "{ok:?}");
        let wrong_variant = compare_image(&resolved(Some(true)), &guest(true, "containerdisk"));
        assert_eq!(
            wrong_variant
                .iter()
                .find(|c| c.id == "cross.variant")
                .unwrap()
                .status,
            Status::Fail
        );
    }

    #[test]
    fn runtimes_map_and_compare() {
        assert_eq!(expected_runtime("runsc"), Some("gvisor"));
        assert_eq!(expected_runtime("docker"), Some("container"));
        assert_eq!(expected_runtime("weird"), None);
        let mut g = guest(true, "rootfs");
        g.environment.runtime = "container".into();
        assert_eq!(cross_runtime("gvisor", &g)[0].status, Status::Fail);
        assert_eq!(cross_runtime("runc", &g)[0].status, Status::Pass);
        assert!(cross_runtime("weird", &g).is_empty());
    }
}
