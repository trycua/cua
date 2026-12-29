//! Conversions between the runtime types and `cua.daemon.v1`.

use crate::{Error, Result, SandboxRecord};
use cua_proto::daemon::v1 as pb;
use cua_sandbox_core::{Probe, ProviderKind, Status};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Provider → wire.
pub fn provider_to_pb(p: ProviderKind) -> pb::SandboxProvider {
    match p {
        ProviderKind::Local => pb::SandboxProvider::Local,
        ProviderKind::Direct => pb::SandboxProvider::Direct,
        ProviderKind::Contrib => pb::SandboxProvider::Contrib,
    }
}

/// Wire → provider (`None` for unspecified).
pub fn provider_from_pb(p: i32) -> Option<ProviderKind> {
    match pb::SandboxProvider::try_from(p).unwrap_or_default() {
        pb::SandboxProvider::Local => Some(ProviderKind::Local),
        pb::SandboxProvider::Direct => Some(ProviderKind::Direct),
        pb::SandboxProvider::Contrib => Some(ProviderKind::Contrib),
        pb::SandboxProvider::Unspecified => None,
    }
}

pub fn state_to_pb(s: &Status) -> pb::SandboxState {
    match s {
        Status::Running => pb::SandboxState::Running,
        Status::Suspended | Status::Stopped => pb::SandboxState::Stopped,
        Status::Provisioning => pb::SandboxState::Provisioning,
        Status::Unknown(_) => pb::SandboxState::Unspecified,
    }
}

#[cfg(any(feature = "client", test))]
pub fn state_from_pb(s: i32, detail: &str) -> Status {
    match pb::SandboxState::try_from(s).unwrap_or_default() {
        pb::SandboxState::Running => Status::Running,
        pb::SandboxState::Stopped => Status::Stopped,
        pb::SandboxState::Provisioning => Status::Provisioning,
        _ => Status::Unknown(detail.to_string()),
    }
}

/// Probe → wire.
pub fn probe_to_pb(p: &Probe) -> pb::ReadinessProbe {
    match p {
        Probe::Tcp(port) => pb::ReadinessProbe {
            port: *port as u32,
            http_path: String::new(),
            http_status: 0,
        },
        Probe::Http { port, path, status } => pb::ReadinessProbe {
            port: *port as u32,
            http_path: path.clone(),
            http_status: status.unwrap_or(0) as u32,
        },
    }
}

/// Wire → probe.
pub fn probe_from_pb(p: &pb::ReadinessProbe) -> Result<Probe> {
    let port = u16::try_from(p.port)
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| Error::InvalidArgument(format!("probe port {} out of range", p.port)))?;
    Ok(if p.http_path.is_empty() {
        Probe::Tcp(port)
    } else {
        Probe::Http {
            port,
            path: p.http_path.clone(),
            status: (p.http_status != 0).then_some(p.http_status as u16),
        }
    })
}

pub fn ts(t: SystemTime) -> pbjson_types::Timestamp {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    pbjson_types::Timestamp {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    }
}

/// A checkpoint record on the wire.
#[allow(dead_code)] // used by the server feature
pub fn checkpoint_to_pb(c: &cua_sandbox_core::CheckpointRecord) -> pb::Checkpoint {
    let created = c.created_at.replace("+00:00", "Z");
    pb::Checkpoint {
        name: c.name.clone(),
        source: c.source.clone(),
        runtime_type: c.runtime_type.clone(),
        created_at: humantime::parse_rfc3339_weak(&created).ok().map(ts),
        image: c
            .template
            .image
            .get("registry")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        pinned: c.pinned,
        shared_memory: c.shared_memory,
        release_with_forks: c.release_with_forks,
        forks: c.holders.len() as u32,
        host: String::new(),
    }
}

/// A checkpoint another machine of yours holds (`HostSnapshot`), as a
/// `Checkpoint` naming that machine.
#[cfg(feature = "spaces")]
pub fn host_snapshot_to_pb(s: &cua_proto::env::v1::HostSnapshot, host: &str) -> pb::Checkpoint {
    pb::Checkpoint {
        name: s.name.clone(),
        source: s.source.clone(),
        runtime_type: s.runtime_type.clone(),
        created_at: (s.created_at_ms > 0).then(|| {
            ts(UNIX_EPOCH + Duration::from_millis(u64::try_from(s.created_at_ms).unwrap_or(0)))
        }),
        image: s.image.clone(),
        pinned: s.pinned,
        shared_memory: s.shared_memory,
        host: host.to_string(),
        ..Default::default()
    }
}

#[cfg(any(feature = "client", test))]
pub fn from_ts(t: &pbjson_types::Timestamp) -> SystemTime {
    UNIX_EPOCH + Duration::new(t.seconds.max(0) as u64, t.nanos.max(0) as u32)
}

pub fn dur(d: Duration) -> pbjson_types::Duration {
    pbjson_types::Duration {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    }
}

#[allow(dead_code)] // used by the server feature
///
/// Capped at [`MAX_WIRE_DURATION`]: callers add it to the current time, and
/// a time past what the system clock can hold is a panic. A lifetime like
/// that would also be saved, and panic again on every later look at it.
pub fn from_dur(d: &pbjson_types::Duration) -> Duration {
    Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32).min(MAX_WIRE_DURATION)
}

/// The longest duration taken from the wire: 100 years, which means "for
/// good" to every caller.
pub const MAX_WIRE_DURATION: Duration = Duration::from_secs(100 * 365 * 86_400);

/// Record → wire.
pub fn info_to_pb(r: &SandboxRecord) -> pb::Sandbox {
    pb::Sandbox {
        name: r.name.clone(),
        provider: provider_to_pb(r.provider) as i32,
        state: state_to_pb(&r.status) as i32,
        image: r.image.clone().unwrap_or_default(),
        endpoints: r.endpoints.clone().into_iter().collect(),
        labels: r.labels.clone().into_iter().collect(),
        created_at: r.created_at.map(ts),
        error: match &r.status {
            Status::Unknown(u) => u.clone(),
            _ => String::new(),
        },
        runtime_type: r.runtime_type.clone(),
        ephemeral: r.ephemeral,
        services: r
            .services
            .iter()
            .map(|(k, v)| (k.clone(), *v as u32))
            .collect(),
        location: r.location.clone(),
        expires_at: r.expires_at.map(ts),
        provider_details: r.provider_details.clone().into_iter().collect(),
        id: r.id.clone(),
        kind: r.kind.clone(),
        runtime: r.runtime.clone(),
        stop_reason: r.stop_reason.clone().unwrap_or_default(),
    }
}

#[cfg(any(feature = "client", test))]
/// Wire → record.
pub fn info_from_pb(s: &pb::Sandbox) -> SandboxRecord {
    let location = if s.location.is_empty() {
        crate::runtime::location_of(provider_from_pb(s.provider).unwrap_or(ProviderKind::Direct))
            .to_string()
    } else {
        s.location.clone()
    };
    SandboxRecord {
        // A daemon from before qualified ids sends none.
        id: if s.id.is_empty() {
            cua_sandbox_core::refs::canonical(&format!("{location}:{}", s.name))
                .unwrap_or_else(|_| s.name.clone())
        } else {
            s.id.clone()
        },
        name: s.name.clone(),
        provider: provider_from_pb(s.provider).unwrap_or(ProviderKind::Direct),
        runtime_type: s.runtime_type.clone(),
        status: state_from_pb(s.state, &s.error),
        ephemeral: s.ephemeral,
        services: s
            .services
            .iter()
            .map(|(k, v)| (k.clone(), *v as u16))
            .collect(),
        image: (!s.image.is_empty()).then(|| s.image.clone()),
        labels: s.labels.clone().into_iter().collect(),
        endpoints: s.endpoints.clone().into_iter().collect(),
        created_at: s.created_at.as_ref().map(from_ts),
        kind: s.kind.clone(),
        runtime: s.runtime.clone(),
        location,
        expires_at: s.expires_at.as_ref().map(from_ts),
        provider_details: s.provider_details.clone().into_iter().collect(),
        // Not on the daemon wire.
        image_info: None,
        stop_reason: (!s.stop_reason.is_empty()).then(|| s.stop_reason.clone()),
    }
}

/// Public URL → wire.
#[allow(dead_code)] // used by the server feature
pub fn public_url_to_pb(u: &crate::shares::PublicUrl) -> pb::PublicUrl {
    pb::PublicUrl {
        id: u.id.clone(),
        url: u.url.clone(),
        expires_at: Some(ts(u.expires_at)),
        sandbox: u.sandbox.clone(),
        service: u.service.clone(),
        provider_details: u.provider_details.clone().into_iter().collect(),
    }
}

#[cfg(any(feature = "client", test))]
/// Wire → public URL.
pub fn public_url_from_pb(u: &pb::PublicUrl) -> crate::shares::PublicUrl {
    crate::shares::PublicUrl {
        id: u.id.clone(),
        url: u.url.clone(),
        expires_at: u.expires_at.as_ref().map(from_ts).unwrap_or(UNIX_EPOCH),
        sandbox: u.sandbox.clone(),
        service: u.service.clone(),
        provider_details: u.provider_details.clone().into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn record_roundtrips() {
        let r = SandboxRecord {
            id: "local:dev".into(),
            name: "dev".into(),
            provider: ProviderKind::Local,
            runtime_type: "qemu".into(),
            status: Status::Running,
            ephemeral: true,
            services: [("env".to_string(), 3211u16)].into(),
            image: Some("img".into()),
            labels: BTreeMap::new(),
            endpoints: [("env".to_string(), "https://x".to_string())].into(),
            created_at: Some(UNIX_EPOCH + Duration::from_secs(5)),
            location: "local".into(),
            kind: "vm".into(),
            runtime: "qemu".into(),
            expires_at: Some(UNIX_EPOCH + Duration::from_secs(905)),
            provider_details: [("backend".to_string(), "qemu".to_string())].into(),
            image_info: None,
            stop_reason: Some("out of memory".into()),
        };
        assert_eq!(info_from_pb(&info_to_pb(&r)), r);
        // An older daemon sends no id: it is derived from the location.
        let mut old = info_to_pb(&r);
        old.id.clear();
        assert_eq!(info_from_pb(&old).id, "local:dev");
    }

    #[test]
    fn probes_roundtrip() {
        for p in [
            Probe::Tcp(22),
            Probe::Http {
                port: 8000,
                path: "/status".into(),
                status: Some(200),
            },
        ] {
            assert_eq!(probe_from_pb(&probe_to_pb(&p)).unwrap(), p);
        }
        assert!(probe_from_pb(&pb::ReadinessProbe::default()).is_err());
    }
}

/// A sidecar from the wire (an empty name derives from the image).
pub fn sidecar_from_pb(s: pb::Sidecar) -> Result<cua_sandbox_core::Sidecar> {
    let ports = s
        .ports
        .iter()
        .map(|p| {
            u16::try_from(*p)
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| Error::InvalidArgument(format!("sidecar port {p}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut c = cua_sandbox_core::Sidecar::new(s.image);
    if !s.name.is_empty() {
        c.name = s.name;
    }
    c.command = (!s.command.is_empty()).then_some(s.command);
    c.env = s.env.into_iter().collect();
    c.ports = ports;
    Ok(c)
}

/// A sidecar to the wire.
pub fn sidecar_to_pb(s: &cua_sandbox_core::Sidecar) -> pb::Sidecar {
    pb::Sidecar {
        name: s.name.clone(),
        image: s.image.clone(),
        command: s.command.clone().unwrap_or_default(),
        env: s.env.clone().into_iter().collect(),
        ports: s.ports.iter().map(|p| u32::from(*p)).collect(),
    }
}

/// Registry credentials from the wire.
pub fn registry_secret_from_pb(
    s: pb::RegistrySecret,
) -> Result<cua_sandbox_core::RegistryCredentials> {
    if s.username.is_empty() || s.password.is_empty() {
        return Err(Error::InvalidArgument(
            "registry secret needs a username and a password".into(),
        ));
    }
    let c = cua_sandbox_core::RegistryCredentials::new(s.username, s.password);
    Ok(if s.registry.is_empty() {
        c
    } else {
        c.for_registry(s.registry)
    })
}

/// Registry credentials to the wire (loopback daemon only).
pub fn registry_secret_to_pb(c: &cua_sandbox_core::RegistryCredentials) -> pb::RegistrySecret {
    pb::RegistrySecret {
        registry: c.registry.clone().unwrap_or_default(),
        username: c.username.clone(),
        password: c.password.clone(),
    }
}

fn layer_from_pb(l: pb::ImageLayer) -> Result<cua_image::spec::ImageLayer> {
    use cua_image::spec::ImageLayer as L;
    Ok(match l.r#type.as_str() {
        "apt_install" => L::AptInstall {
            packages: l.packages,
        },
        "pip_install" => L::PipInstall {
            packages: l.packages,
        },
        "uv_install" => L::UvInstall {
            packages: l.packages,
        },
        "run" => L::Run { command: l.command },
        "app_install" => L::AppInstall { app_id: l.app_id },
        other => {
            return Err(Error::InvalidArgument(format!(
                "unknown image layer type {other:?}"
            )));
        }
    })
}

fn layer_to_pb(l: &cua_image::spec::ImageLayer) -> pb::ImageLayer {
    use cua_image::spec::ImageLayer as L;
    let mut out = pb::ImageLayer::default();
    match l {
        L::AptInstall { packages } => {
            out.r#type = "apt_install".into();
            out.packages = packages.clone();
        }
        L::PipInstall { packages } => {
            out.r#type = "pip_install".into();
            out.packages = packages.clone();
        }
        L::UvInstall { packages } => {
            out.r#type = "uv_install".into();
            out.packages = packages.clone();
        }
        L::Run { command } => {
            out.r#type = "run".into();
            out.command = command.clone();
        }
        L::AppInstall { app_id } => {
            out.r#type = "app_install".into();
            out.app_id = app_id.clone();
        }
    }
    out
}

/// Image layers from the wire (`from` is the sandbox's image).
pub fn build_from_pb(b: pb::ImageBuild) -> Result<cua_sandbox_core::BuildSpec> {
    Ok(cua_sandbox_core::BuildSpec {
        from: String::new(),
        layers: b
            .layers
            .into_iter()
            .map(layer_from_pb)
            .collect::<Result<_>>()?,
        env: b.env.into_iter().collect(),
        ports: b
            .ports
            .iter()
            .map(|p| {
                u16::try_from(*p).map_err(|_| Error::InvalidArgument(format!("image port {p}")))
            })
            .collect::<Result<_>>()?,
        files: b
            .files
            .into_iter()
            .map(|f| cua_sandbox_core::BuildFile {
                source: f.source.into(),
                destination: f.destination,
            })
            .collect(),
        timeout: b.timeout.as_ref().map(from_dur),
    })
}

/// Image layers to the wire.
pub fn build_to_pb(b: &cua_sandbox_core::BuildSpec) -> pb::ImageBuild {
    pb::ImageBuild {
        layers: b.layers.iter().map(layer_to_pb).collect(),
        env: b.env.clone().into_iter().collect(),
        ports: b.ports.iter().map(|p| u32::from(*p)).collect(),
        files: b
            .files
            .iter()
            .map(|f| pb::BuildFile {
                source: f.source.display().to_string(),
                destination: f.destination.clone(),
            })
            .collect(),
        timeout: b.timeout.map(dur),
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    #[test]
    fn forkable_travels_in_a_create_request_to_the_create_options() {
        let req = crate::CreateRequest {
            location: Some("local".into()),
            image: "ghcr.io/trycua/linux:24.04".into(),
            forkable: true,
            ..Default::default()
        };
        let wire = create_request_to_pb(req);
        assert!(wire.forkable);
        let back = create_request_from_pb(wire).unwrap();
        assert!(back.forkable);
        let o = crate::runtime::options_from(
            back,
            cua_sandbox_core::ProviderKind::Local,
            cua_sandbox_core::placement::Kind::Vm,
            cua_sandbox_core::placement::Runtime::Qemu,
        )
        .unwrap();
        assert!(o.forkable);
        assert!(
            !create_request_from_pb(pb::CreateSandboxRequest::default())
                .unwrap()
                .forkable
        );
    }

    #[test]
    fn options_from_fills_catalog_os_when_request_omits_it() {
        let make = |image: &str, os: Option<&str>| {
            let req = crate::CreateRequest {
                location: Some("local".into()),
                image: image.into(),
                os: os.map(str::to_string),
                ..Default::default()
            };
            crate::runtime::options_from(
                req,
                cua_sandbox_core::ProviderKind::Local,
                cua_sandbox_core::placement::Kind::Auto,
                cua_sandbox_core::placement::Runtime::Auto,
            )
            .unwrap()
            .os
        };
        for (image, want) in [
            ("ghcr.io/trycua/windows:11", "windows"),
            ("vm:ghcr.io/trycua/windows:11", "windows"),
            ("ghcr.io/trycua/windows:10", "windows"),
            ("ghcr.io/trycua/windows:2022", "windows"),
            ("ghcr.io/trycua/windows:2025", "windows"),
            ("ghcr.io/trycua/macos:26", "macos"),
            ("lume:ghcr.io/trycua/macos:26", "macos"),
            ("disk:/tmp/windows.qcow2", "linux"),
            ("python:3.12-slim", "linux"),
        ] {
            assert_eq!(make(image, None), want, "image={image}");
            assert_eq!(make(image, Some("   ")), want, "blank os image={image}");
        }
        assert_eq!(
            make("registry.example/custom:1", Some("windows")),
            "windows"
        );
    }

    #[test]
    fn files_travels_in_a_create_request_and_a_bad_word_is_refused() {
        for (keep, word) in [(None, ""), (Some(true), "keep"), (Some(false), "discard")] {
            let req = crate::CreateRequest {
                location: Some("local".into()),
                image: "ghcr.io/trycua/linux:24.04".into(),
                keep_files: keep,
                ..Default::default()
            };
            let wire = create_request_to_pb(req);
            assert_eq!(wire.files, word);
            assert_eq!(create_request_from_pb(wire).unwrap().keep_files, keep);
        }
        let wire = pb::CreateSandboxRequest {
            files: "forever".into(),
            ..Default::default()
        };
        assert!(create_request_from_pb(wire).is_err());
    }

    #[test]
    fn sidecars_secrets_and_builds_round_trip() {
        let mut c = cua_sandbox_core::Sidecar::new("redis:7-alpine");
        c.ports = vec![6379];
        c.env.insert("A".into(), "1".into());
        c.command = Some(vec!["redis-server".into()]);
        assert_eq!(sidecar_from_pb(sidecar_to_pb(&c)).unwrap(), c);
        let unnamed = pb::Sidecar {
            image: "ghcr.io/me/db:1".into(),
            ..Default::default()
        };
        assert_eq!(sidecar_from_pb(unnamed).unwrap().name, "db");
        assert!(
            sidecar_from_pb(pb::Sidecar {
                image: "x".into(),
                ports: vec![70000],
                ..Default::default()
            })
            .is_err()
        );

        let creds = cua_sandbox_core::RegistryCredentials::new("u", "p").for_registry("ghcr.io");
        assert_eq!(
            registry_secret_from_pb(registry_secret_to_pb(&creds)).unwrap(),
            creds
        );
        assert!(registry_secret_from_pb(pb::RegistrySecret::default()).is_err());

        let b = cua_sandbox_core::BuildSpec {
            from: String::new(),
            layers: vec![
                cua_sandbox_core::ImageLayer::PipInstall {
                    packages: vec!["mcp".into()],
                },
                cua_sandbox_core::ImageLayer::Run {
                    command: "true".into(),
                },
            ],
            env: [("K".to_string(), "v".to_string())].into(),
            ports: vec![8765],
            files: vec![cua_sandbox_core::BuildFile {
                source: "/tmp/x".into(),
                destination: "/x".into(),
            }],
            timeout: Some(Duration::from_secs(60)),
        };
        assert_eq!(build_from_pb(build_to_pb(&b)).unwrap(), b);
        let bad = pb::ImageBuild {
            layers: vec![pb::ImageLayer {
                r#type: "brew_install".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(build_from_pb(bad).is_err());
    }
}

/// A daemon create request from its protocol form.
#[allow(deprecated)]
pub fn create_request_from_pb(r: pb::CreateSandboxRequest) -> Result<crate::CreateRequest> {
    use crate::CreateRequest;
    let non_empty = |s: String| (!s.is_empty()).then_some(s);
    let wait_for = r
        .wait_for
        .iter()
        .map(probe_from_pb)
        .collect::<Result<Vec<_>>>()?;
    let ports = r
        .ports
        .iter()
        .map(|p| u16::try_from(*p).map_err(|_| Error::InvalidArgument("port".into())))
        .collect::<Result<Vec<_>>>()?;
    let create = CreateRequest {
        location: non_empty(r.location),
        kind: non_empty(r.kind),
        runtime: non_empty(r.runtime),
        provider: provider_from_pb(r.provider),
        name: non_empty(r.name),
        image: r.image,
        url: non_empty(r.url),
        token: non_empty(r.token),
        pool: non_empty(r.local_pool),
        os: non_empty(r.os),
        cpus: Some(r.cpus),
        memory_mb: Some(r.memory_mb),
        ports,
        services: r.services.into_iter().map(|(k, v)| (k, v as u16)).collect(),
        wait_for,
        ready_timeout: r.ready_timeout.as_ref().map(from_dur),
        env: r.env.into_iter().collect(),
        command: (!r.command.is_empty()).then_some(r.command),
        labels: r.labels.into_iter().collect(),
        sidecars: r
            .sidecars
            .into_iter()
            .map(crate::convert::sidecar_from_pb)
            .collect::<Result<Vec<_>>>()?,
        registry_credentials: r
            .registry_secret
            .map(crate::convert::registry_secret_from_pb)
            .transpose()?,
        build: r.build.map(crate::convert::build_from_pb).transpose()?,
        container_runtime: non_empty(r.container_runtime),
        network: non_empty(r.network),
        owner_pid: (r.owner_pid > 0).then_some(r.owner_pid),
        keep_on_failure: r.keep_on_failure,
        gpu: non_empty(r.gpu),
        headless: r.headless,
        spacesd: r.spacesd,
        profile: non_empty(r.profile),
        forkable: r.forkable,
        keep_files: cua_sandbox_core::parse_files(&r.files).map_err(Error::InvalidArgument)?,
    };
    Ok(create)
}

/// A daemon create request in its protocol form.
#[allow(deprecated)]
pub fn create_request_to_pb(r: crate::CreateRequest) -> pb::CreateSandboxRequest {
    pb::CreateSandboxRequest {
        location: r.location.clone().unwrap_or_default(),
        kind: r.kind.clone().unwrap_or_default(),
        runtime: r.runtime.clone().unwrap_or_default(),
        name: r.name.unwrap_or_default(),
        provider: r
            .provider
            .map(|p| provider_to_pb(p) as i32)
            .unwrap_or_default(),
        image: r.image,
        local_pool: r.pool.unwrap_or_default(),
        url: r.url.unwrap_or_default(),
        token: r.token.unwrap_or_default(),
        labels: r.labels.into_iter().collect(),
        os: r.os.unwrap_or_default(),
        cpus: r.cpus.unwrap_or_default(),
        memory_mb: r.memory_mb.unwrap_or_default(),
        ports: r.ports.iter().map(|p| *p as u32).collect(),
        services: r.services.into_iter().map(|(k, v)| (k, v as u32)).collect(),
        wait_for: r.wait_for.iter().map(probe_to_pb).collect(),
        ready_timeout: r.ready_timeout.map(dur),
        env: r.env.into_iter().collect(),
        command: r.command.unwrap_or_default(),
        sidecars: r
            .sidecars
            .iter()
            .map(crate::convert::sidecar_to_pb)
            .collect(),
        registry_secret: r
            .registry_credentials
            .as_ref()
            .map(crate::convert::registry_secret_to_pb),
        build: r.build.as_ref().map(crate::convert::build_to_pb),
        container_runtime: r.container_runtime.clone().unwrap_or_default(),
        network: r.network.clone().unwrap_or_default(),
        owner_pid: r.owner_pid.unwrap_or_default(),
        keep_on_failure: r.keep_on_failure,
        gpu: r.gpu.clone().unwrap_or_default(),
        headless: r.headless,
        spacesd: r.spacesd,
        profile: r.profile.clone().unwrap_or_default(),
        forkable: r.forkable,
        files: cua_sandbox_core::files_word(r.keep_files).to_string(),
    }
}

/// A pool in its protocol form.
pub fn pool_to_pb(p: &crate::PoolInfo) -> pb::Pool {
    pb::Pool {
        name: p.name.clone(),
        image: p.image.clone(),
        location: p.location.clone(),
        kind: p.kind.clone(),
        runtime: p.runtime.clone(),
        cpus: p.cpus,
        memory_mb: p.memory_mb,
        min: p.min,
        max: p.max,
        idle: p.idle.map(dur),
        ready: p.ready,
        starting: p.starting,
        status: p.status.clone(),
    }
}

#[cfg(any(feature = "client", test))]
/// A pool from its protocol form.
pub fn pool_from_pb(p: pb::Pool) -> crate::PoolInfo {
    crate::PoolInfo {
        name: p.name,
        image: p.image,
        location: p.location,
        kind: p.kind,
        runtime: p.runtime,
        cpus: p.cpus,
        memory_mb: p.memory_mb,
        min: p.min,
        max: p.max,
        idle: p.idle.as_ref().map(from_dur),
        ready: p.ready,
        starting: p.starting,
        status: p.status,
    }
}
