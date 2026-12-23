//! Container-engine discovery: find the Docker-API socket the user's CLI would
//! use (DOCKER_HOST → docker context → well-known sockets) and classify what
//! kind of engine sits behind it (Colima, Docker Desktop, OrbStack, Podman,
//! native Linux). The kind decides how gVisor can be provisioned.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::host;

/// What runs the engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineKind {
    /// Colima VM (profile name).
    Colima {
        profile: String,
    },
    DockerDesktop,
    OrbStack,
    Podman,
    /// dockerd directly on a Linux host.
    NativeLinux,
    Unknown,
}

/// A discovered engine endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineEndpoint {
    /// `unix:///path`, `npipe:////./pipe/...`, `tcp://...`.
    pub uri: String,
    /// Where the endpoint came from (`DOCKER_HOST`, `context:<name>`, `socket`).
    pub source: String,
    pub kind: EngineKind,
}

/// If `version` (from `GET /version`) is Podman's Docker-compatible API,
/// returns its `major.minor.patch` libpod API version (defaulting to `"4.0.0"`
/// when no numeric prefix is present). Podman identifies itself in
/// `Components` as `"Podman Engine"` even when serving `/var/run/docker.sock`.
pub fn podman_api_version(version: &bollard::models::SystemVersion) -> Option<String> {
    let component = version.components.as_ref().and_then(|cs| {
        cs.iter()
            .find(|c| c.name.to_ascii_lowercase().contains("podman"))
    });
    let platform_is_podman = version
        .platform
        .as_ref()
        .is_some_and(|p| p.name.to_ascii_lowercase().contains("podman"));
    if component.is_none() && !platform_is_podman {
        return None;
    }
    let raw = component
        .map(|c| c.version.as_str())
        .filter(|v| !v.trim().is_empty())
        .or(version.version.as_deref())
        .unwrap_or_default();
    Some(normalize_libpod_version(raw).unwrap_or_else(|| "4.0.0".to_string()))
}

fn normalize_libpod_version(raw: &str) -> Option<String> {
    let core = raw
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()?;
    let parts: Vec<&str> = core.split('.').collect();
    if !(1..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(match parts.as_slice() {
        [maj] => format!("{maj}.0.0"),
        [maj, min] => format!("{maj}.{min}.0"),
        [maj, min, pat] => format!("{maj}.{min}.{pat}"),
        _ => return None,
    })
}

/// Classify an engine from its socket path/URI.
pub fn classify(uri: &str) -> EngineKind {
    let path = uri.trim_start_matches("unix://");
    if let Some(idx) = path.find("/.colima/") {
        let rest = &path[idx + "/.colima/".len()..];
        let profile = rest.split('/').next().unwrap_or("default");
        let profile = if profile == "docker.sock" {
            "default"
        } else {
            profile
        };
        return EngineKind::Colima {
            profile: profile.to_string(),
        };
    }
    if path.contains("/.orbstack/") {
        return EngineKind::OrbStack;
    }
    if path.contains("podman") {
        return EngineKind::Podman;
    }
    if path.contains("/.docker/run/docker.sock")
        || path.contains("docker.raw.sock")
        || uri.contains("dockerDesktop")
    {
        return EngineKind::DockerDesktop;
    }
    if cfg!(target_os = "linux") && (path == "/var/run/docker.sock" || path == "/run/docker.sock") {
        return EngineKind::NativeLinux;
    }
    EngineKind::Unknown
}

/// Read the docker CLI's current context endpoint from `docker_config_dir`
/// (`~/.docker`). Returns `(context_name, host_uri)`.
pub fn context_endpoint(
    docker_config_dir: &Path,
    env_context: Option<&str>,
) -> Option<(String, String)> {
    let name = match env_context {
        Some(n) => n.to_string(),
        None => {
            let cfg: serde_json::Value =
                serde_json::from_slice(&std::fs::read(docker_config_dir.join("config.json")).ok()?)
                    .ok()?;
            cfg.get("currentContext")?.as_str()?.to_string()
        }
    };
    if name == "default" {
        return None;
    }
    // Context metadata lives in contexts/meta/<sha256(name)>/meta.json; scan
    // rather than hash so we need no digest dependency here.
    let meta_root = docker_config_dir.join("contexts").join("meta");
    for entry in std::fs::read_dir(meta_root).ok()?.flatten() {
        let Ok(raw) = std::fs::read(entry.path().join("meta.json")) else {
            continue;
        };
        let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            continue;
        };
        if meta.get("Name").and_then(|v| v.as_str()) == Some(name.as_str()) {
            let host = meta
                .pointer("/Endpoints/docker/Host")?
                .as_str()?
                .to_string();
            return Some((name, host));
        }
    }
    None
}

/// Well-known engine sockets, most specific first.
fn well_known_sockets() -> Vec<PathBuf> {
    let home = host::home_dir();
    let mut v = vec![
        home.join(".colima/default/docker.sock"),
        home.join(".colima/docker.sock"),
        home.join(".orbstack/run/docker.sock"),
        home.join(".docker/run/docker.sock"),
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
    ];
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        v.push(PathBuf::from(&rt).join("docker.sock"));
        v.push(PathBuf::from(rt).join("podman/podman.sock"));
    }
    v
}

/// Docker Desktop's engine pipe on Windows (the docker CLI's `default`
/// context).
#[cfg(windows)]
const WINDOWS_ENGINE_PIPE: &str = r"\\.\pipe\docker_engine";

/// Docker Desktop's own Linux-engine pipe: present as soon as Docker Desktop
/// has started, even when the CLI's `docker_engine` proxy pipe or the docker
/// context file is not there yet (or was written after this process started).
#[cfg(windows)]
const WINDOWS_DESKTOP_LINUX_PIPE: &str = r"\\.\pipe\dockerDesktopLinuxEngine";

/// Whether a named pipe exists. A pipe whose listening instance is taken at
/// this instant answers ERROR_PIPE_BUSY (231) to a probe: busy is there,
/// where `Path::exists` says no (CUA-1523).
#[cfg(windows)]
fn pipe_exists(path: &str) -> bool {
    match std::fs::metadata(path) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(231),
    }
}

/// How to get a container engine on this host, for "no engine found".
pub fn install_hint() -> &'static str {
    match std::env::consts::OS {
        "linux" => {
            "install Docker Engine (`curl -fsSL https://get.docker.com | sh`, then \
             `sudo systemctl enable --now docker`) or Podman (`systemctl --user enable --now \
             podman.socket`)"
        }
        "macos" => {
            "install one (`brew install colima docker && colima start`, Docker Desktop or \
             OrbStack), or set `runtime.linux` to `auto` to use the built-in Linux runtime"
        }
        "windows" => {
            "install Docker Desktop (https://docs.docker.com/desktop/setup/install/windows-install/) \
             and start it"
        }
        _ => "install Docker or Podman and start it",
    }
}

/// How to start the engine `kind`, for "the engine does not answer".
pub fn start_hint(kind: &EngineKind) -> &'static str {
    match kind {
        EngineKind::Colima { .. } => "start it with `colima start`",
        EngineKind::DockerDesktop => "open Docker Desktop and wait until it says it is running",
        EngineKind::OrbStack => "start it with `orb start`",
        EngineKind::Podman if cfg!(target_os = "linux") => {
            "start it with `systemctl --user start podman.socket`"
        }
        EngineKind::Podman => "start it with `podman machine start`",
        EngineKind::NativeLinux => "start it with `sudo systemctl start docker`",
        EngineKind::Unknown if cfg!(target_os = "linux") => {
            "start it (`sudo systemctl start docker`, or `systemctl --user start podman.socket`)"
        }
        EngineKind::Unknown => "start your container engine",
    }
}

/// How to get access to `socket`, for "permission denied".
pub fn permission_hint(socket: &str) -> String {
    if cfg!(target_os = "linux") {
        format!(
            "permission denied on {socket}: add yourself to the `docker` group \
             (`sudo usermod -aG docker $USER`, then log out and back in), or use rootless \
             Docker or Podman"
        )
    } else {
        format!("permission denied on {socket}: check that your user may use the engine's socket")
    }
}

/// What a connect to a Unix engine socket found before speaking HTTP.
#[derive(Debug, PartialEq, Eq)]
pub enum SocketCheck {
    /// Something accepted the connection.
    Accepting,
    /// The socket file is gone (or dangling): no engine is installed or running.
    Missing,
    /// Nothing listens on it: the engine is installed but not running.
    NotListening,
    /// This user may not connect.
    PermissionDenied,
    /// Any other error (kept as text).
    Other(String),
}

/// Connects to the Unix socket behind `uri` (`unix:///path` or a path)
/// without speaking HTTP, so "not running" and "permission denied" are
/// told apart before the ping. `None` for other URIs (tcp, npipe) and when
/// the connect does not finish in 5 s (a hung engine: the ping decides).
pub async fn check_socket(uri: &str) -> Option<SocketCheck> {
    #[cfg(unix)]
    {
        let path = uri
            .strip_prefix("unix://")
            .or_else(|| uri.starts_with('/').then_some(uri))?;
        let connect = tokio::net::UnixStream::connect(path);
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), connect)
            .await
            .ok()?;
        Some(match r {
            Ok(_) => SocketCheck::Accepting,
            Err(e) => match e.kind() {
                std::io::ErrorKind::PermissionDenied => SocketCheck::PermissionDenied,
                std::io::ErrorKind::NotFound => SocketCheck::Missing,
                std::io::ErrorKind::ConnectionRefused => SocketCheck::NotListening,
                _ => SocketCheck::Other(e.to_string()),
            },
        })
    }
    #[cfg(not(unix))]
    {
        let _ = uri;
        None
    }
}

fn docker_config_dir() -> PathBuf {
    std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| host::home_dir().join(".docker"))
}

/// The docker CLI's current context when its Unix socket is gone: an
/// engine that is installed but stopped (Docker Desktop quit). For the
/// "no engine" message only; [`discover`] never returns it.
pub fn stopped_context() -> Option<EngineEndpoint> {
    let env_ctx = std::env::var("DOCKER_CONTEXT").ok();
    let (name, h) = context_endpoint(&docker_config_dir(), env_ctx.as_deref())?;
    let path = h.strip_prefix("unix://")?;
    (!Path::new(path).exists()).then(|| EngineEndpoint {
        kind: classify(&h),
        uri: h.clone(),
        source: format!("context:{name}"),
    })
}

/// Find the engine endpoint the way the docker CLI would.
pub fn discover() -> Option<EngineEndpoint> {
    if let Ok(h) = std::env::var("DOCKER_HOST")
        && !h.is_empty()
    {
        return Some(EngineEndpoint {
            kind: classify(&h),
            uri: h,
            source: "DOCKER_HOST".into(),
        });
    }
    // `runtime.container_path` (with `runtime.container = system`): the
    // engine that binary talks to.
    if let Some(bin) = crate::kinds::configured_bin(crate::kinds::RuntimeKind::Container)
        && let Some(h) = endpoint_of_binary(&bin)
    {
        return Some(EngineEndpoint {
            kind: classify(&h),
            uri: h,
            source: format!("runtime.container_path {}", bin.display()),
        });
    }
    let docker_dir = docker_config_dir();
    let env_ctx = std::env::var("DOCKER_CONTEXT").ok();
    if let Some((name, h)) = context_endpoint(&docker_dir, env_ctx.as_deref()) {
        let path = h.trim_start_matches("unix://");
        if !h.starts_with("unix://") || Path::new(path).exists() {
            return Some(EngineEndpoint {
                kind: classify(&h),
                uri: h,
                source: format!("context:{name}"),
            });
        }
    }
    #[cfg(windows)]
    if pipe_exists(WINDOWS_ENGINE_PIPE) {
        return Some(EngineEndpoint {
            uri: "npipe:////./pipe/docker_engine".into(),
            source: "socket".into(),
            kind: EngineKind::DockerDesktop,
        });
    }
    #[cfg(windows)]
    if pipe_exists(WINDOWS_DESKTOP_LINUX_PIPE) {
        return Some(EngineEndpoint {
            uri: "npipe:////./pipe/dockerDesktopLinuxEngine".into(),
            source: "socket".into(),
            kind: EngineKind::DockerDesktop,
        });
    }
    well_known_sockets()
        .into_iter()
        .find(|p| p.exists())
        .map(|p| {
            let uri = format!("unix://{}", p.display());
            EngineEndpoint {
                kind: classify(&uri),
                uri,
                source: "socket".into(),
            }
        })
}

/// The engine endpoint a `docker` or `podman` binary uses (its current
/// context, or its machine's socket), asked once per binary (bounded).
pub fn endpoint_of_binary(bin: &Path) -> Option<String> {
    use std::sync::Mutex;
    static CACHE: Mutex<Vec<(PathBuf, Option<String>)>> = Mutex::new(Vec::new());
    if let Some((_, h)) = CACHE.lock().ok()?.iter().find(|(p, _)| p == bin) {
        return h.clone();
    }
    let podman = bin
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains("podman"));
    let asks: &[&[&str]] = if podman {
        &[
            &[
                "machine",
                "inspect",
                "--format",
                "{{.ConnectionInfo.PodmanSocket.Path}}",
            ],
            &["info", "--format", "{{.Host.RemoteSocket.Path}}"],
        ]
    } else {
        &[&[
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ]]
    };
    let found = asks
        .iter()
        .find_map(|args| bounded_output(bin, args))
        .map(|h| endpoint_uri(&h))
        .filter(|h| !h.is_empty());
    if let Ok(mut c) = CACHE.lock() {
        c.push((bin.to_path_buf(), found.clone()));
    }
    found
}

/// A socket path as a `unix://` URI; anything with a scheme as it is.
fn endpoint_uri(h: &str) -> String {
    let h = h.trim().trim_matches('"');
    if h.starts_with('/') {
        format!("unix://{h}")
    } else {
        h.to_string()
    }
}

/// `bin args`'s first line, when it succeeds within a few seconds.
fn bounded_output(bin: &Path, args: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut child = host::no_window(&mut Command::new(bin))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().ok()? {
            Some(status) if status.success() => break,
            Some(_) => return None,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    out.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('<'))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A docker binary's own context names the engine Spaces then use.
    #[cfg(unix)]
    #[test]
    fn a_binary_names_its_engine() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("docker");
        std::fs::write(
            &bin,
            "#!/bin/sh\n[ \"$1 $2\" = \"context inspect\" ] && echo /Users/me/.orbstack/run/docker.sock\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            endpoint_of_binary(&bin).as_deref(),
            Some("unix:///Users/me/.orbstack/run/docker.sock")
        );
        assert_eq!(endpoint_uri("tcp://1.2.3.4:2375"), "tcp://1.2.3.4:2375");
        assert_eq!(endpoint_of_binary(&d.path().join("missing")), None);
    }

    #[test]
    fn classifies_common_engines() {
        assert_eq!(
            classify("unix:///Users/me/.colima/default/docker.sock"),
            EngineKind::Colima {
                profile: "default".into()
            }
        );
        assert_eq!(
            classify("unix:///Users/me/.colima/work/docker.sock"),
            EngineKind::Colima {
                profile: "work".into()
            }
        );
        assert_eq!(
            classify("unix:///Users/me/.orbstack/run/docker.sock"),
            EngineKind::OrbStack
        );
        assert_eq!(
            classify("unix:///Users/me/.docker/run/docker.sock"),
            EngineKind::DockerDesktop
        );
        assert_eq!(
            classify("unix:///run/user/1000/podman/podman.sock"),
            EngineKind::Podman
        );
    }

    #[test]
    fn detects_podman_from_version_response() {
        let podman: bollard::models::SystemVersion = serde_json::from_value(serde_json::json!({
            "Platform": { "Name": "linux/amd64/nixos-26.11" },
            "Components": [{ "Name": "Podman Engine", "Version": "6.2.1-dev" }],
            "Version": "6.2.1-dev"
        }))
        .unwrap();
        assert_eq!(podman_api_version(&podman).as_deref(), Some("6.2.1"));

        let short: bollard::models::SystemVersion = serde_json::from_value(serde_json::json!({
            "Platform": { "Name": "Podman" },
            "Version": "v5.8"
        }))
        .unwrap();
        assert_eq!(podman_api_version(&short).as_deref(), Some("5.8.0"));

        let unversioned: bollard::models::SystemVersion =
            serde_json::from_value(serde_json::json!({
                "Components": [{ "Name": "Podman Engine", "Version": "" }]
            }))
            .unwrap();
        assert_eq!(podman_api_version(&unversioned).as_deref(), Some("4.0.0"));

        let docker: bollard::models::SystemVersion = serde_json::from_value(serde_json::json!({
            "Platform": { "Name": "Docker Engine - Community" },
            "Components": [{ "Name": "Engine", "Version": "29.9.0" }],
            "Version": "29.9.0"
        }))
        .unwrap();
        assert_eq!(podman_api_version(&docker), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn check_socket_tells_not_running_from_missing_and_up() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("docker.sock");
        let uri = format!("unix://{}", path.display());
        assert_eq!(check_socket(&uri).await, Some(SocketCheck::Missing));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_eq!(check_socket(&uri).await, Some(SocketCheck::Accepting));
        // The engine stopped and left its socket file behind.
        drop(listener);
        // A child another test forks can hold the listener a moment longer.
        let mut seen = None;
        for _ in 0..50 {
            seen = check_socket(&uri).await;
            if seen == Some(SocketCheck::NotListening) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(seen, Some(SocketCheck::NotListening));
        assert_eq!(check_socket("tcp://127.0.0.1:2375").await, None);
    }

    #[test]
    fn hints_name_this_hosts_commands() {
        if cfg!(target_os = "linux") {
            assert!(install_hint().contains("get.docker.com"));
            assert!(start_hint(&EngineKind::NativeLinux).contains("systemctl start docker"));
            assert!(permission_hint("unix:///var/run/docker.sock").contains("usermod -aG docker"));
        }
        if cfg!(target_os = "macos") {
            assert!(install_hint().contains("colima"));
        }
        assert!(
            start_hint(&EngineKind::Colima {
                profile: "default".into()
            })
            .contains("colima start")
        );
    }

    #[test]
    fn reads_current_context_from_docker_config() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("config.json"),
            r#"{"auths":{},"currentContext":"colima"}"#,
        )
        .unwrap();
        let meta = d.path().join("contexts/meta/abc123");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(
            meta.join("meta.json"),
            r#"{"Name":"colima","Metadata":{},"Endpoints":{"docker":{"Host":"unix:///x/.colima/default/docker.sock","SkipTLSVerify":false}}}"#,
        )
        .unwrap();
        let (name, host) = context_endpoint(d.path(), None).unwrap();
        assert_eq!(name, "colima");
        assert_eq!(host, "unix:///x/.colima/default/docker.sock");
        assert!(context_endpoint(d.path(), Some("default")).is_none());
        assert!(context_endpoint(d.path(), Some("missing")).is_none());
    }
}
