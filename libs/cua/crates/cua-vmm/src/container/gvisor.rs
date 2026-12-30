//! Provisioning gVisor (`runsc`) into a container engine.
//!
//! `runsc` must exist inside the engine's Linux environment *and* be
//! registered with dockerd, persistently:
//!
//! * **Colima** regenerates `/etc/docker/daemon.json` on every start, so
//!   `runsc install` inside the VM is lost after `colima restart`. The binary
//!   is installed in the VM (a pinned release; the VM disk persists) and the runtime is
//!   registered in Colima's own profile config,
//!   `~/.colima/<profile>/colima.yaml` → `docker.runtimes.runsc.path`, followed
//!   by `colima restart --profile <p>`. **The restart stops every running
//!   container in that engine**, which is why provisioning is opt-in
//!   (`ContainerConfig::allow_install_runsc`).
//! * **Native Linux dockerd**: `runsc install` writes `/etc/docker/daemon.json`
//!   (persistent there), then dockerd is restarted (`sudo -n`).
//! * **Docker Desktop**: runtimes are configured in `~/.docker/daemon.json`
//!   (Settings → Docker Engine), but its VM root filesystem is immutable and
//!   reset on restart, so there is nowhere persistent to put the `runsc`
//!   binary. Not automatable; we explain instead.
//! * **OrbStack / Podman**: not automatable; we explain instead.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::engine::EngineKind;

/// Where `runsc` lands inside the engine VM (gVisor's own package path).
pub const RUNSC_PATH: &str = "/usr/bin/runsc";

/// The pinned gVisor release: the one baked into the built-in runtime's disk.
pub const VERSION: &str = crate::managed::GVISOR_VERSION;

/// SHA-512 of the pinned release's `gvisor.tar.bz2` for x86_64.
pub const SHA512_X86_64: &str = "7c899979bed334f0987888c41e545cede8e1f7e67a257978c8de244c3867e32bc30d08491e9af36720273c502acd01d8d86c9844ebcbe125790c43fe6bdf563e";
/// SHA-512 of the pinned release's `gvisor.tar.bz2` for aarch64.
pub const SHA512_AARCH64: &str = "9438f926b8fadee8c0b8c5c2c954cfc957618acd5d9e1d669e442a9366412dd8794e210b9ce8c7a880a49c8ee9f4f040943a11edae00893d2b22ca844c61de93";

/// A `sh` script (run as root) that installs the pinned gVisor release into
/// `/usr/bin`, laid out like gVisor's own package: `runsc`, its containerd
/// shim and the `gvisor-bin/` helpers `runsc` looks for next to itself. The
/// tarball must match the SHA-512 pinned here before anything is unpacked;
/// a mismatch or an unknown CPU installs nothing and fails. Does not
/// register `runsc` with dockerd.
///
/// Run it in a shell of its own: it relies on `set -e`, which a shell
/// ignores inside `||`, `&&` and `if`.
pub fn install_release_script() -> String {
    format!(
        r#"set -eu
case "$(uname -m)" in
  x86_64) arch=x86_64 sum={SHA512_X86_64} ;;
  aarch64|arm64) arch=aarch64 sum={SHA512_AARCH64} ;;
  *) echo "cua: no pinned gVisor for $(uname -m)" >&2; exit 1 ;;
esac
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq ca-certificates curl bzip2 >/dev/null
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --proto '=https' --proto-redir '=https' --retry 5 -o "$work/gvisor.tar.bz2" "https://storage.googleapis.com/gvisor/releases/release/{VERSION}/$arch/gvisor.tar.bz2"
echo "$sum  $work/gvisor.tar.bz2" | sha512sum -c - >/dev/null || {{ echo "cua: gVisor {VERSION} does not match its pinned SHA-512; not installed" >&2; exit 1; }}
mkdir "$work/gvisor"
tar -xjf "$work/gvisor.tar.bz2" -C "$work/gvisor" --no-same-owner
install -d -m 0755 /usr/bin/gvisor-bin
install -m 0755 "$work"/gvisor/gvisor-bin/* /usr/bin/gvisor-bin/
install -m 0755 "$work/gvisor/containerd-shim-runsc-v1" /usr/bin/containerd-shim-runsc-v1
install -m 0755 "$work/gvisor/runsc" {RUNSC_PATH}
"#
    )
}

/// [`install_release_script`], unless the engine already has a `runsc`.
pub fn install_binary_script() -> String {
    format!(
        "set -eu\nif ! command -v runsc >/dev/null 2>&1; then\n(\n{})\nfi\n",
        install_release_script()
    )
}

/// The flags `runsc` is registered with. `--allow-suid`: gVisor ignores
/// setuid bits by default, so the Space user could not `sudo` or mount FUSE
/// through `fusermount3`. The elevation stays inside the sandbox's kernel.
///
/// `--overlay2=none` keeps the root filesystem on the engine's disk (through
/// the gofer), so a container Space's files survive `stop` and `start` as
/// `stop_space` promises ("its disk is kept"). gVisor's default,
/// `--overlay2=root:self`, keeps rootfs writes in a private filestore that is
/// gone when the sandbox exits: every stop emptied `~`, `/tmp` and `/opt`.
/// With the root on the gofer a Space can create Unix sockets in it only with
/// `--host-uds=create` (the pool hosts register runsc the same way,
/// `cua_byoc::hosts::RUNSC_ARGS`).
///
/// The `cua-runsc` wrapper ([`super::snapshot::WRAPPER_RUNTIME`]) keeps the
/// default: its memory checkpoints, forks and warm starts store the root
/// overlay, which a host-backed root would not carry.
pub const RUNSC_ARGS: &[&str] = &["--allow-suid", "--overlay2=none", "--host-uds=create"];

/// Whether a registered `runsc` keeps a container's root filesystem across a
/// stop (`--overlay2=none`), from its `runtimeArgs`.
pub fn keeps_files(args: &[String]) -> bool {
    args.iter().any(|a| a == "--overlay2=none")
}

/// Native Linux: install, register in /etc/docker/daemon.json, restart dockerd.
pub fn linux_script() -> String {
    format!(
        "{}runsc install -- {}\n(systemctl restart docker || service docker restart)\n",
        install_binary_script(),
        RUNSC_ARGS.join(" ")
    )
}

/// The `runsc:` entry of a Docker `runtimes` map in YAML (Colima's
/// `docker:` config), at `indent`.
pub fn runsc_yaml_entry(indent: usize, runsc_path: &str) -> String {
    let p = " ".repeat(indent);
    let mut s = format!("{p}runsc:\n{p}  path: {runsc_path}\n{p}  runtimeArgs:");
    for a in RUNSC_ARGS {
        s.push_str(&format!("\n{p}    - {a}"));
    }
    s
}

/// One provisioning step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    /// Run a host command.
    Run { argv: Vec<String> },
    /// Register `runsc` in a Colima profile config (`docker.runtimes.runsc`).
    ColimaRuntime { config: PathBuf },
}

/// How `runsc` would be installed for an engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    /// Human description for `doctor` output and logs.
    pub description: String,
    pub steps: Vec<Step>,
    /// Running containers in this engine will be stopped.
    pub restarts_engine: bool,
}

/// `$COLIMA_HOME` or `~/.colima`.
pub fn colima_home() -> PathBuf {
    std::env::var_os("COLIMA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::host::home_dir().join(".colima"))
}

/// The install plan for `kind`, or `Err(hint)` when it cannot be automated.
pub fn install_plan(kind: &EngineKind) -> Result<InstallPlan, String> {
    match kind {
        EngineKind::Colima { profile } => {
            let s = |v: &str| v.to_string();
            Ok(InstallPlan {
                description: format!(
                    "install runsc in the Colima VM (profile '{profile}'), register it in colima.yaml \
                     (docker.runtimes.runsc) and `colima restart` (stops running containers)"
                ),
                steps: vec![
                    Step::Run {
                        argv: vec![
                            s("colima"), s("ssh"), s("--profile"), profile.clone(), s("--"),
                            s("sudo"), s("sh"), s("-c"), install_binary_script(),
                        ],
                    },
                    Step::ColimaRuntime { config: colima_home().join(profile).join("colima.yaml") },
                    Step::Run { argv: vec![s("colima"), s("restart"), s("--profile"), profile.clone()] },
                ],
                restarts_engine: true,
            })
        }
        EngineKind::NativeLinux => Ok(InstallPlan {
            description: "install runsc on this Linux host, `runsc install` into /etc/docker/daemon.json and restart dockerd (sudo -n)".into(),
            steps: vec![Step::Run {
                argv: vec!["sudo".into(), "-n".into(), "sh".into(), "-c".into(), linux_script()],
            }],
            restarts_engine: true,
        }),
        EngineKind::DockerDesktop => Err(
            "Docker Desktop registers runtimes in ~/.docker/daemon.json (Settings → Docker Engine), but its VM has no \
             persistent place for the runsc binary; use Colima (`brew install colima docker && colima start`) or a Linux \
             host for gVisor isolation"
                .into(),
        ),
        EngineKind::OrbStack => Err(
            "OrbStack does not support custom OCI runtimes; use Colima or a Linux host for gVisor isolation".into(),
        ),
        EngineKind::Podman => Err("install runsc on the Podman machine and add it to containers.conf `runtimes`".into()),
        EngineKind::Unknown => Err(
            "unknown engine; install runsc (https://gvisor.dev/docs/user_guide/install/) and register it with dockerd".into(),
        ),
    }
}

/// Add `docker.runtimes.runsc.path` to a colima.yaml, preserving comments and
/// everything else. Returns `None` when it is already registered.
///
/// Handles the shapes Colima writes: a top-level `docker: {}` (the default),
/// a `docker:` block with other keys, and an existing `runtimes:` map.
pub fn colima_yaml_with_runsc(yaml: &str, runsc_path: &str) -> Option<String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let entry = |indent: usize| runsc_yaml_entry(indent, runsc_path);
    let docker = lines.iter().position(|l| {
        l.trim_end() == "docker: {}" || l.trim_end() == "docker:" || l.starts_with("docker: ")
    });
    let mut out: Vec<String> = Vec::new();
    match docker {
        None => {
            out.extend(lines.iter().map(|s| s.to_string()));
            out.push(format!("docker:\n  runtimes:\n{}", entry(4)));
        }
        Some(i) if lines[i].trim_end() != "docker:" => {
            // `docker: {}` (or an inline map we only handle when empty).
            if lines[i].trim_end() != "docker: {}" {
                return None;
            }
            out.extend(lines[..i].iter().map(|s| s.to_string()));
            out.push(format!("docker:\n  runtimes:\n{}", entry(4)));
            out.extend(lines[i + 1..].iter().map(|s| s.to_string()));
        }
        Some(i) => {
            // Block form: find the block's extent (indented or blank lines).
            let end = (i + 1..lines.len())
                .find(|&j| {
                    let l = lines[j];
                    !l.trim().is_empty() && !l.starts_with(' ') && !l.starts_with('\t')
                })
                .unwrap_or(lines.len());
            let block = &lines[i + 1..end];
            if block.iter().any(|l| l.trim_start().starts_with("runsc:")) {
                return None;
            }
            out.extend(lines[..=i].iter().map(|s| s.to_string()));
            match block.iter().position(|l| {
                l.trim_start().starts_with("runtimes:") && !l.trim_start().starts_with('#')
            }) {
                Some(r) if block[r].trim_end().ends_with("{}") => {
                    let indent = block[r].len() - block[r].trim_start().len();
                    for (k, l) in block.iter().enumerate() {
                        if k == r {
                            out.push(format!("{}runtimes:", " ".repeat(indent)));
                            out.push(entry(indent + 2));
                        } else {
                            out.push(l.to_string());
                        }
                    }
                }
                Some(r) => {
                    let indent = block[r].len() - block[r].trim_start().len();
                    for (k, l) in block.iter().enumerate() {
                        out.push(l.to_string());
                        if k == r {
                            out.push(entry(indent + 2));
                        }
                    }
                }
                None => {
                    out.push(format!("  runtimes:\n{}", entry(4)));
                    out.extend(block.iter().map(|s| s.to_string()));
                }
            }
            out.extend(lines[end..].iter().map(|s| s.to_string()));
        }
    }
    let mut s = out.join("\n");
    if yaml.ends_with('\n') {
        s.push('\n');
    }
    Some(s)
}

/// Apply [`colima_yaml_with_runsc`] to a file (keeping a `.bak`).
pub fn register_in_colima_config(config: &Path) -> std::io::Result<bool> {
    let yaml = std::fs::read_to_string(config)?;
    match colima_yaml_with_runsc(&yaml, RUNSC_PATH) {
        None => Ok(false),
        Some(new) => {
            std::fs::write(config.with_extension("yaml.bak"), &yaml)?;
            std::fs::write(config, new)?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colima_plan_registers_in_colima_yaml_and_restarts() {
        let p = install_plan(&EngineKind::Colima {
            profile: "default".into(),
        })
        .unwrap();
        assert!(p.restarts_engine);
        let Step::Run { argv } = &p.steps[0] else {
            panic!()
        };
        assert_eq!(
            &argv[..6],
            ["colima", "ssh", "--profile", "default", "--", "sudo"]
        );
        assert!(
            !argv.last().unwrap().contains("runsc install"),
            "daemon.json registration is lost on colima start"
        );
        assert!(
            matches!(&p.steps[1], Step::ColimaRuntime { config } if config.ends_with("default/colima.yaml"))
        );
        assert_eq!(
            p.steps[2],
            Step::Run {
                argv: vec![
                    "colima".into(),
                    "restart".into(),
                    "--profile".into(),
                    "default".into()
                ]
            }
        );
    }

    #[test]
    fn unsupported_engines_explain_why() {
        assert!(
            install_plan(&EngineKind::DockerDesktop)
                .unwrap_err()
                .contains("daemon.json")
        );
        let Step::Run { argv } = &install_plan(&EngineKind::NativeLinux).unwrap().steps[0] else {
            panic!()
        };
        assert!(argv.contains(&"-n".to_string()) && argv.last().unwrap().contains("runsc install"));
    }

    /// The pins are the ones the built-in runtime's disk is built from.
    #[test]
    fn the_pinned_gvisor_is_the_one_the_runtime_disk_carries() {
        let env = include_str!("../../../../../images/runtime-gvisor/versions.env");
        let get = |k: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("{k} in versions.env"))
        };
        assert_eq!(get("GVISOR_VERSION"), VERSION);
        assert_eq!(get("GVISOR_SHA512_amd64"), SHA512_X86_64);
        assert_eq!(get("GVISOR_SHA512_arm64"), SHA512_AARCH64);
        for (arch, key) in [
            ("x86_64", "GVISOR_URL_amd64"),
            ("aarch64", "GVISOR_URL_arm64"),
        ] {
            assert_eq!(
                install_release_script()
                    .split('"')
                    .find(|w| w.starts_with("https://"))
                    .unwrap()
                    .replace("$arch", arch),
                get(key)
            );
        }
    }

    #[test]
    fn gvisor_is_installed_only_from_the_pinned_release() {
        for script in [
            install_release_script(),
            install_binary_script(),
            linux_script(),
        ] {
            for unpinned in [
                "archive.key",
                "gpg",
                "sources.list",
                "release main",
                "latest",
            ] {
                assert!(!script.contains(unpinned), "{unpinned}: {script}");
            }
            assert!(script.contains(SHA512_X86_64) && script.contains(SHA512_AARCH64));
            let checked = script.find("sha512sum -c").unwrap();
            assert!(script.find("curl -fsSL").unwrap() < checked);
            assert!(checked < script.find("tar -xjf").unwrap());
        }
    }

    /// Runs the real script against stub tools: `curl` writes `body`, `uname
    /// -m` says `arch`, and `tar` and `install` leave a mark when reached.
    #[cfg(unix)]
    fn run_install(arch: &str, body: &str, sha512sum: &str) -> (bool, String, bool) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("unpacked");
        let tool = |name: &str, text: String| {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool("uname", format!("echo {arch}"));
        tool("apt-get", "exit 0".into());
        tool(
            "curl",
            format!(
                "while [ $# -gt 1 ]; do [ \"$1\" = -o ] && printf %s '{body}' > \"$2\"; shift; done"
            ),
        );
        tool("sha512sum", sha512sum.into());
        for t in ["tar", "install"] {
            tool(t, format!(": > '{}'", mark.display()));
        }
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &install_release_script()])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            mark.exists(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_changed_gvisor_download_or_an_unknown_cpu_installs_nothing() {
        // `sha512sum -c -` for hosts without it (macOS).
        let real = "read sum file; [ \"$(shasum -a 512 \"$file\" 2>/dev/null | cut -d' ' -f1)\" = \"$sum\" ]";
        for arch in ["x86_64", "aarch64"] {
            let (ok, err, unpacked) = run_install(arch, "changed", real);
            assert!(!ok && !unpacked, "{arch}: {err}");
            assert!(err.contains("pinned SHA-512"), "{arch}: {err}");
        }
        let (ok, err, unpacked) = run_install("riscv64", "x", "exit 0");
        assert!(!ok && !unpacked, "{err}");
        assert!(err.contains("no pinned gVisor for riscv64"), "{err}");
        // A match goes on to unpack.
        let (_, err, unpacked) = run_install("x86_64", "x", "exit 0");
        assert!(unpacked, "{err}");
    }

    const RUNSC: &str = "  runtimes:\n    runsc:\n      path: /usr/bin/runsc\n      runtimeArgs:\n        - --allow-suid\n        - --overlay2=none\n        - --host-uds=create";

    /// gVisor ignores setuid bits unless runsc runs with `--allow-suid`, so
    /// without it the Space user cannot `sudo` or `fusermount3` (#4667).
    #[test]
    fn runsc_is_registered_with_setuid_allowed() {
        assert!(
            linux_script()
                .contains("runsc install -- --allow-suid --overlay2=none --host-uds=create\n"),
            "{}",
            linux_script()
        );
        let out = colima_yaml_with_runsc("docker: {}\n", RUNSC_PATH).unwrap();
        assert!(
            out.contains("      runtimeArgs:\n        - --allow-suid\n"),
            "{out}"
        );
    }

    /// `stop_space` promises "its disk is kept". With gVisor's default
    /// `--overlay2=root:self` every stop emptied the Space's root filesystem.
    #[test]
    fn runsc_keeps_a_stopped_containers_files_and_can_still_make_sockets() {
        assert!(RUNSC_ARGS.contains(&"--overlay2=none"));
        assert!(RUNSC_ARGS.contains(&"--host-uds=create"));
        assert!(keeps_files(
            &RUNSC_ARGS.iter().map(|a| a.to_string()).collect::<Vec<_>>()
        ));
        assert!(!keeps_files(&["--allow-suid".to_string()]));
        let out = colima_yaml_with_runsc("docker: {}\n", RUNSC_PATH).unwrap();
        assert!(out.contains("        - --overlay2=none\n"), "{out}");
        assert!(out.contains("        - --host-uds=create\n"), "{out}");
    }

    #[test]
    fn colima_yaml_default_empty_docker_map() {
        let y = "cpu: 4\n# Docker daemon config\ndocker: {}\n\n# vm type\nvmType: vz\n";
        let out = colima_yaml_with_runsc(y, RUNSC_PATH).unwrap();
        assert_eq!(
            out,
            format!("cpu: 4\n# Docker daemon config\ndocker:\n{RUNSC}\n\n# vm type\nvmType: vz\n")
        );
        assert!(
            colima_yaml_with_runsc(&out, RUNSC_PATH).is_none(),
            "idempotent"
        );
    }

    #[test]
    fn colima_yaml_block_with_other_keys_and_existing_runtimes() {
        let y = "docker:\n  features:\n    buildkit: true\nvmType: vz\n";
        let out = colima_yaml_with_runsc(y, RUNSC_PATH).unwrap();
        assert_eq!(
            out,
            format!("docker:\n{RUNSC}\n  features:\n    buildkit: true\nvmType: vz\n")
        );

        let y = "docker:\n  runtimes:\n    crun:\n      path: /usr/bin/crun\nvmType: vz\n";
        let out = colima_yaml_with_runsc(y, RUNSC_PATH).unwrap();
        assert_eq!(
            out,
            "docker:\n  runtimes:\n    runsc:\n      path: /usr/bin/runsc\n      runtimeArgs:\n        - --allow-suid\n        - --overlay2=none\n        - --host-uds=create\n    crun:\n      path: /usr/bin/crun\nvmType: vz\n"
        );

        let y = "docker:\n  runtimes: {}\n";
        assert_eq!(
            colima_yaml_with_runsc(y, RUNSC_PATH).unwrap(),
            format!("docker:\n{RUNSC}\n")
        );

        // The shape the orchestrator applied on this machine is left alone.
        let y = "docker:\n  runtimes:\n    runsc:\n      path: /usr/bin/runsc\n\n# Virtual Machine type\nvmType: vz\n";
        assert!(colima_yaml_with_runsc(y, RUNSC_PATH).is_none());
    }

    #[test]
    fn colima_yaml_without_docker_key_appends() {
        let out = colima_yaml_with_runsc("cpu: 2\n", RUNSC_PATH).unwrap();
        assert_eq!(out, format!("cpu: 2\ndocker:\n{RUNSC}\n"));
    }
}
